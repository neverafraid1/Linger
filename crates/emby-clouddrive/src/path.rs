//! Canonical path formatting, boundary-safe prefix overrides, and bidirectional
//! CloudDrive <-> media-server mount path resolution.

use crate::proto::MountPoint;

/// Single canonical path format: forward slashes, collapsed duplicate slashes
/// (preserving leading `//` for UNC paths), no trailing slash except `/` and
/// Windows drive roots like `E:/`.
pub struct PathFormat;

impl PathFormat {
    pub fn canonical(path: &str) -> String {
        if path.is_empty() {
            return String::new();
        }
        let slashed = path.replace('\\', "/");
        let unc_prefix_len = if slashed.starts_with("//") { 2 } else { 0 };
        let mut collapsed = String::with_capacity(slashed.len());
        collapsed.push_str(&slashed[..unc_prefix_len]);
        let mut prev_slash = false;
        for ch in slashed[unc_prefix_len..].chars() {
            if ch == '/' {
                if prev_slash {
                    continue;
                }
                prev_slash = true;
            } else {
                prev_slash = false;
            }
            collapsed.push(ch);
        }

        while collapsed.len() > 1 && collapsed.ends_with('/') && !collapsed.ends_with(":/") {
            collapsed.pop();
        }
        collapsed
    }

    /// Returns `Some(tail)` when `path` equals `prefix` or sits directly beneath
    /// it on a path-separator boundary. `tail` is empty on exact match or starts
    /// with `/`.
    pub fn is_under(path: &str, prefix: &str) -> Option<String> {
        let p = Self::canonical(path);
        let mut q = Self::canonical(prefix);
        if p.is_empty() || q.is_empty() {
            return None;
        }
        if p == q {
            return Some(String::new());
        }
        if q == "/" {
            return Some(if p.starts_with('/') {
                p
            } else {
                format!("/{p}")
            });
        }
        if q.ends_with('/') {
            q.pop();
            if q.is_empty() {
                return None;
            }
            if p == q {
                return Some(String::new());
            }
        }
        if p.len() <= q.len() || !p.starts_with(&q) {
            return None;
        }
        if p.as_bytes()[q.len()] != b'/' {
            return None;
        }
        Some(p[q.len()..].to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixOverride {
    pub from: String,
    pub to: String,
}

/// Parse multi-line `cd2_prefix=>server_prefix` override rules.
/// Sorted by descending canonical `from` length so the most specific rule wins.
pub fn parse_prefix_overrides(raw: &str) -> Vec<PrefixOverride> {
    let mut rules = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once("=>") else {
            continue;
        };
        let from = PathFormat::canonical(lhs.trim());
        let to = PathFormat::canonical(rhs.trim());
        if from.is_empty() || to.is_empty() {
            continue;
        }
        rules.push(PrefixOverride { from, to });
    }
    rules.sort_by(|a, b| {
        b.from
            .len()
            .cmp(&a.from.len())
            .then_with(|| a.from.cmp(&b.from))
    });
    rules
}

/// Apply the longest boundary-matching prefix override to `path`.
pub fn apply_prefix_overrides(path: &str, overrides: &[PrefixOverride]) -> String {
    let canon = PathFormat::canonical(path);
    if canon.is_empty() {
        return canon;
    }
    for rule in overrides {
        if let Some(tail) = PathFormat::is_under(&canon, &rule.from) {
            return join_canonical(&rule.to, &tail);
        }
    }
    canon
}

fn join_canonical(base: &str, tail: &str) -> String {
    if tail.is_empty() {
        return PathFormat::canonical(base);
    }
    let base_canon = PathFormat::canonical(base);
    if base_canon == "/" {
        return PathFormat::canonical(tail);
    }
    PathFormat::canonical(&format!("{base_canon}{tail}"))
}

/// Shared bidirectional mount-table resolver (longest-prefix match everywhere).
pub struct PathResolver;

impl PathResolver {
    /// Resolve a media-server path to its CloudDrive virtual path using the
    /// longest matching mounted prefix (after applying `overrides`).
    pub fn server_path_to_cloud_path(
        server_path: &str,
        mounts: &[MountPoint],
        overrides: &[PrefixOverride],
    ) -> Option<String> {
        let mut best: Option<(usize, String)> = None;

        for mount in mounts {
            if !mount.is_mounted || mount.mount_path.is_empty() || mount.source_dir.is_empty() {
                continue;
            }
            let server_prefix = apply_prefix_overrides(&mount.mount_path, overrides);
            if server_prefix.is_empty() {
                continue;
            }
            if best
                .as_ref()
                .is_some_and(|(best_len, _)| server_prefix.len() <= *best_len)
            {
                continue;
            }
            let Some(tail) = PathFormat::is_under(server_path, &server_prefix) else {
                continue;
            };
            let cloud_base = PathFormat::canonical(&mount.source_dir);
            let resolved = if cloud_base == "/" {
                if tail.is_empty() {
                    "/".to_string()
                } else {
                    tail
                }
            } else {
                join_canonical(&cloud_base, &tail)
            };
            best = Some((server_prefix.len(), resolved));
        }

        best.map(|(_, path)| path)
    }

    /// Map a CloudDrive virtual path to all matching media-server paths across
    /// active mounts (after applying `overrides`).
    pub fn cloud_path_to_server_paths(
        cloud_path: &str,
        mounts: &[MountPoint],
        overrides: &[PrefixOverride],
    ) -> Vec<String> {
        let mut out = Vec::new();
        for mount in mounts {
            if !mount.is_mounted || mount.mount_path.is_empty() || mount.source_dir.is_empty() {
                continue;
            }
            let Some(tail) = PathFormat::is_under(cloud_path, &mount.source_dir) else {
                continue;
            };
            let server_base = apply_prefix_overrides(&mount.mount_path, overrides);
            if server_base.is_empty() {
                continue;
            }
            let mapped = join_canonical(&server_base, &tail);
            if !out.contains(&mapped) {
                out.push(mapped);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mount(mount_path: &str, source_dir: &str, is_mounted: bool) -> MountPoint {
        MountPoint {
            mount_path: mount_path.into(),
            source_dir: source_dir.into(),
            local_mount: true,
            read_only: false,
            is_mounted,
        }
    }

    #[test]
    fn canonical_handles_posix_windows_unc_and_trailing_slashes() {
        assert_eq!(PathFormat::canonical(""), "");
        assert_eq!(PathFormat::canonical("/"), "/");
        assert_eq!(
            PathFormat::canonical("/CloudNAS//115///Movies/"),
            "/CloudNAS/115/Movies"
        );
        assert_eq!(PathFormat::canonical(r"E:\"), "E:/");
        assert_eq!(
            PathFormat::canonical(r"E:\123云盘\Movies\"),
            "E:/123云盘/Movies"
        );
        assert_eq!(
            PathFormat::canonical(r"\\nas\share\Movies\"),
            "//nas/share/Movies"
        );
    }

    #[test]
    fn is_under_enforces_directory_boundary_and_drive_roots() {
        assert_eq!(
            PathFormat::is_under("/mnt/media/Movies/a.mkv", "/mnt/media"),
            Some("/Movies/a.mkv".into())
        );
        assert_eq!(
            PathFormat::is_under("/mnt/media", "/mnt/media"),
            Some(String::new())
        );
        // Must NOT swallow sibling prefix!
        assert_eq!(
            PathFormat::is_under("/mnt/mediaserver/a.mkv", "/mnt/media"),
            None
        );
        // Windows drive root
        assert_eq!(
            PathFormat::is_under(r"E:\123云盘\Movies\a.mkv", r"E:\"),
            Some("/123云盘/Movies/a.mkv".into())
        );
        assert_eq!(PathFormat::is_under(r"E:\", r"E:\"), Some(String::new()));
        // POSIX root
        assert_eq!(
            PathFormat::is_under("/115/Movies", "/"),
            Some("/115/Movies".into())
        );
    }

    #[test]
    fn prefix_overrides_use_longest_match_and_directory_boundary() {
        // Shorter rule listed first MUST NOT shadow more specific nested rule.
        let rules = parse_prefix_overrides("/mnt/cd=>/media\n/mnt/cd/115=>/media/fast115\n");
        assert_eq!(
            apply_prefix_overrides("/mnt/cd/115/Movies/a.mkv", &rules),
            "/media/fast115/Movies/a.mkv"
        );
        // Must NOT corrupt `/mnt/cd2/Movies` into `/media2/Movies`!
        assert_eq!(
            apply_prefix_overrides("/mnt/cd2/Movies/a.mkv", &rules),
            "/mnt/cd2/Movies/a.mkv"
        );
        assert_eq!(
            apply_prefix_overrides("/mnt/cd/Movies/a.mkv", &rules),
            "/media/Movies/a.mkv"
        );
        assert_eq!(apply_prefix_overrides("/mnt/cd", &rules), "/media");
    }

    #[test]
    fn server_to_cloud_picks_longest_matching_nested_mount() {
        let mounts = vec![
            mount("/CloudNAS", "/", true),
            mount("/CloudNAS/115", "/115open/Media", true),
            mount("/CloudNAS/disabled", "/disabled", false),
        ];
        let overrides = parse_prefix_overrides("/CloudNAS=>/media");

        // Nested mount wins even though `/CloudNAS` appeared first!
        assert_eq!(
            PathResolver::server_path_to_cloud_path("/media/115/Movies/a.mkv", &mounts, &overrides),
            Some("/115open/Media/Movies/a.mkv".into())
        );
        // Root mount handles other paths
        assert_eq!(
            PathResolver::server_path_to_cloud_path("/media/ali/Show/e1.mkv", &mounts, &overrides),
            Some("/ali/Show/e1.mkv".into())
        );
        // Exact mount root resolves to source_dir (or "/")
        assert_eq!(
            PathResolver::server_path_to_cloud_path("/media", &mounts, &overrides),
            Some("/".into())
        );
        // Unmounted entry is ignored
        assert_eq!(
            PathResolver::server_path_to_cloud_path("/media/disabled/a.mkv", &mounts, &overrides),
            Some("/disabled/a.mkv".into()) // falls through to mounted `/`
        );
    }

    #[test]
    fn cloud_to_server_maps_all_matching_mounted_paths() {
        let mounts = vec![
            mount("/CloudNAS", "/", true),
            mount("/mnt/movies", "/115/Movies", true),
            mount("/mnt/unmounted", "/115/Movies", false),
        ];
        let overrides = parse_prefix_overrides("/CloudNAS=>/volume1/CloudNAS");

        let paths = PathResolver::cloud_path_to_server_paths(
            "/115/Movies/Inception (2010)/Inception.mkv",
            &mounts,
            &overrides,
        );
        assert_eq!(
            paths,
            vec![
                "/volume1/CloudNAS/115/Movies/Inception (2010)/Inception.mkv",
                "/mnt/movies/Inception (2010)/Inception.mkv",
            ]
        );
    }
}
