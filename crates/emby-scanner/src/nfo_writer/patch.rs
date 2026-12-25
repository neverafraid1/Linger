//! Use XML events to identify direct children. Copy untouched byte ranges
//! verbatim so vendor extensions do not go through a lossy serialization.
use std::collections::{BTreeMap, VecDeque};

use quick_xml::{Reader, events::Event};

use crate::nfo::{NfoActor, field_locked, parse_str};

struct Child<'a> {
    name: String,
    start: usize,
    xml: &'a str,
}

struct Document<'a> {
    xml: &'a str,
    children: Vec<Child<'a>>,
    close: usize,
    empty_root: Option<String>,
}

impl<'a> Document<'a> {
    fn parse(xml: &'a str) -> Option<Self> {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().check_comments = true;
        let mut children = Vec::new();
        let mut depth = 0usize;
        let mut start = 0;
        let mut close = None;
        let mut empty_root = None;
        loop {
            let before = usize::try_from(reader.buffer_position()).ok()?;
            let event = reader.read_event().ok()?;
            let after = usize::try_from(reader.buffer_position()).ok()?;
            match event {
                Event::Start(ref tag) | Event::Empty(ref tag) => {
                    if close.is_some() || tag.attributes().any(|attr| attr.is_err()) {
                        return None;
                    }
                    if depth == 1 {
                        start = before;
                    }
                    if matches!(event, Event::Start(_)) {
                        depth += 1;
                    } else if depth == 0 {
                        close = Some(after.checked_sub(2)?);
                        empty_root =
                            Some(String::from_utf8_lossy(tag.name().as_ref()).into_owned());
                    } else if depth == 1 {
                        children.push(child(xml, start, after, tag.name().as_ref())?);
                    }
                }
                Event::End(tag) => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        close = Some(before);
                    } else if depth == 1 {
                        children.push(child(xml, start, after, tag.name().as_ref())?);
                    }
                }
                Event::Text(text)
                    if depth == 0 && !text.xml10_content().ok()?.trim().is_empty() =>
                {
                    return None;
                }
                Event::CData(_) | Event::GeneralRef(_) if depth == 0 => return None,
                Event::Eof => break,
                _ => {}
            }
        }
        Some(Self {
            xml,
            children,
            close: close?,
            empty_root,
        })
    }

    fn finish(&self, mut out: String, cursor: usize, additions: Vec<&str>) -> Option<String> {
        out.push_str(self.xml.get(cursor..self.close)?);
        if self.empty_root.is_some() {
            out.push('>');
        }
        for field in additions {
            out.push_str("\n  ");
            out.push_str(field);
        }
        if let Some(root) = &self.empty_root {
            out.push_str(&format!("</{root}>"));
            out.push_str(self.xml.get(self.close + 2..)?);
        } else {
            out.push_str(self.xml.get(self.close..)?);
        }
        Some(out)
    }
}

fn child<'a>(xml: &'a str, start: usize, end: usize, name: &[u8]) -> Option<Child<'a>> {
    Some(Child {
        name: String::from_utf8_lossy(name).to_ascii_lowercase(),
        start,
        xml: xml.get(start..end)?,
    })
}

pub(super) fn apply(existing: &str, generated: &str) -> Option<String> {
    let original = Document::parse(existing)?;
    let local = parse_str(existing).ok()?;
    if local.lock_data {
        return Some(existing.to_owned());
    }
    patch(original, generated, &local.locked_fields, false)
}

fn patch(original: Document<'_>, generated: &str, locks: &[String], actor: bool) -> Option<String> {
    let mut fields = BTreeMap::<String, VecDeque<&str>>::new();
    let mut actors = Vec::new();
    for item in Document::parse(generated)?.children {
        if field_locked(locks, &item.name) {
            continue;
        }
        if item.name == "actor" {
            if let Some(person) = read_actor(item.xml) {
                actors.push((person, item.xml));
            }
        } else {
            fields.entry(item.name).or_default().push_back(item.xml);
        }
    }
    let mut out = String::with_capacity(original.xml.len());
    let mut cursor = 0;
    for item in &original.children {
        out.push_str(original.xml.get(cursor..item.start)?);
        cursor = item.start + item.xml.len();
        if item.name == "actor" && !actors.is_empty() {
            out.push_str(&patch_actor(item.xml, &mut actors)?);
        } else if item.name == "set"
            || (actor
                && matches!(
                    item.name.as_str(),
                    "thumb" | "tmdbid" | "imdbid" | "tvdbid" | "bangumiid"
                ))
        {
            fields.remove(&item.name);
            out.push_str(item.xml);
        } else if let Some(values) = fields.get_mut(&item.name) {
            replace_field(&mut out, item.xml, values.pop_front());
        } else {
            out.push_str(item.xml);
        }
    }
    let additions = fields
        .into_values()
        .flatten()
        .chain(actors.into_iter().map(|(_, xml)| xml))
        .collect();
    original.finish(out, cursor, additions)
}

// Comments within a managed leaf can be interleaved with the old text.
fn replace_field(out: &mut String, original: &str, replacement: Option<&str>) {
    if original.contains("<!--") {
        let mut reader = Reader::from_str(original);
        while let Ok(event) = reader.read_event() {
            match event {
                Event::Comment(comment) => {
                    out.push_str("<!--");
                    out.push_str(&String::from_utf8_lossy(comment.as_ref()));
                    out.push_str("-->");
                }
                Event::Eof => break,
                _ => {}
            }
        }
    }
    if let Some(value) = replacement {
        out.push_str(value);
    }
}

fn read_actor(xml: &str) -> Option<NfoActor> {
    parse_str(&format!("<movie>{xml}</movie>"))
        .ok()?
        .actors
        .pop()
}

fn patch_actor(existing: &str, actors: &mut Vec<(NfoActor, &str)>) -> Option<String> {
    let Some(actor) = read_actor(existing) else {
        return Some(existing.to_owned());
    };
    let index = actors
        .iter()
        .position(|(other, _)| {
            actor
                .provider_ids
                .iter()
                .any(|(key, id)| other.provider_ids.get(key) == Some(id))
        })
        .or_else(|| {
            actors
                .iter()
                .position(|(other, _)| actor.name.eq_ignore_ascii_case(&other.name))
        });
    let Some(index) = index else {
        return Some(existing.to_owned());
    };
    let (_, updated) = actors.remove(index);
    patch(Document::parse(existing)?, updated, &[], true)
}
