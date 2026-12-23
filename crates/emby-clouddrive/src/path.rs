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
        // Only treat `\\host\...` (Windows UNC) or `//host/...` (non-slash 3rd
        // char) as a UNC prefix; POSIX triple-slash `///foo` collapses to `/foo`.
        let is_unc = path.starts_with(r"\\")
            || (slashed.starts_with("//") && slashed.as_bytes().get(2).is_some_and(|&b| b != b'/'));
        let unc_prefix_len = if is_unc { 2 } else { 0 };
        let mut collapsed = String::with_capacity(slashed.len());
        collapsed.push_str(&slashed[..unc_prefix_len]);
        let mut prev_slash = is_unc;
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
            // Only match POSIX absolute paths under `/`; reject Windows drive
            // roots (`E:/...`), UNC paths (`//host/...`), and relative paths.
            if p.starts_with('/') && !p.starts_with("//") {
                return Some(p);
            }
            return None;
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

pub fn join_canonical(base: &str, tail: &str) -> String {
    if tail.is_empty() {
        return PathFormat::canonical(base);
    }
    let base_canon = PathFormat::canonical(base);
    if base_canon == "/" {
        return PathFormat::canonical(tail);
    }
    PathFormat::canonical(&format!("{base_canon}{tail}"))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloudRenameMapping {
    pub pairs: Vec<(String, String)>,
    pub old_paths: Vec<String>,
    pub new_paths: Vec<String>,
}

/// Shared bidirectional mount-table resolver (longest-prefix match everywhere).
pub struct PathResolver;

impl PathResolver {
    fn mount_cloud_to_server(
        cloud_path: &str,
        mount: &MountPoint,
        overrides: &[PrefixOverride],
    ) -> Option<String> {
        if !mount.is_mounted || mount.mount_path.is_empty() || mount.source_dir.is_empty() {
            return None;
        }
        let tail = PathFormat::is_under(cloud_path, &mount.source_dir)?;
        let raw_mounted = join_canonical(&mount.mount_path, &tail);
        let mapped = apply_prefix_overrides(&raw_mounted, overrides);
        (!mapped.is_empty()).then_some(mapped)
    }

    /// Resolve a media-server path to its CloudDrive virtual path using the
    /// longest matching mounted prefix (supporting both mount-root and
    /// subdirectory `overrides`).
    pub fn server_path_to_cloud_path(
        server_path: &str,
        mounts: &[MountPoint],
        overrides: &[PrefixOverride],
    ) -> Option<String> {
        let canon_server = PathFormat::canonical(server_path);
        if canon_server.is_empty() {
            return None;
        }

        // Collect candidate un-overridden CD2 mount paths ordered by descending
        // specificity of the matched override target (`rule.to`), plus raw
        // `canon_server` for mounts without an override. Every candidate must
        // round-trip through `apply_prefix_overrides` back to `canon_server`
        // so shadowed raw mount paths never bypass configured overrides.
        let mut candidates: Vec<(usize, String)> = Vec::new();
        for rule in overrides {
            if let Some(tail) = PathFormat::is_under(&canon_server, &rule.to) {
                let cd2_path = join_canonical(&rule.from, &tail);
                if apply_prefix_overrides(&cd2_path, overrides) == canon_server {
                    candidates.push((rule.to.len(), cd2_path));
                }
            }
        }
        candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
        if apply_prefix_overrides(&canon_server, overrides) == canon_server {
            candidates.push((0, canon_server.clone()));
        }

        let mut best: Option<(usize, usize, String)> = None;
        for (override_len, cd2_path) in candidates {
            for mount in mounts {
                if !mount.is_mounted || mount.mount_path.is_empty() || mount.source_dir.is_empty() {
                    continue;
                }
                let mount_canon = PathFormat::canonical(&mount.mount_path);
                let Some(tail) = PathFormat::is_under(&cd2_path, &mount_canon) else {
                    continue;
                };
                let rank = (override_len, mount_canon.len());
                if best
                    .as_ref()
                    .is_some_and(|(best_ov, best_mount, _)| rank <= (*best_ov, *best_mount))
                {
                    continue;
                }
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
                best = Some((override_len, mount_canon.len(), resolved));
            }
        }

        best.map(|(_, _, path)| path)
    }

    /// Map a CloudDrive virtual path to all matching media-server paths across
    /// active mounts (applying both mount-root and subdirectory `overrides`).
    pub fn cloud_path_to_server_paths(
        cloud_path: &str,
        mounts: &[MountPoint],
        overrides: &[PrefixOverride],
    ) -> Vec<String> {
        let mut out = Vec::new();
        for mount in mounts {
            if let Some(mapped) = Self::mount_cloud_to_server(cloud_path, mount, overrides)
                && !out.contains(&mapped)
            {
                out.push(mapped);
            }
        }
        out
    }

    /// Map a CloudDrive rename `(old_cloud_path -> new_cloud_path)` per mount so
    /// mounts covering both endpoints keep atomic `(old_server, new_server)`
    /// pairs without ever cross-pairing unrelated mounts.
    pub fn cloud_rename_to_server_mapping(
        old_cloud_path: &str,
        new_cloud_path: &str,
        mounts: &[MountPoint],
        overrides: &[PrefixOverride],
    ) -> CloudRenameMapping {
        let mut mapping = CloudRenameMapping::default();
        for mount in mounts {
            let old_mapped = Self::mount_cloud_to_server(old_cloud_path, mount, overrides);
            let new_mapped = Self::mount_cloud_to_server(new_cloud_path, mount, overrides);
            if let Some(ref old_p) = old_mapped
                && !mapping.old_paths.contains(old_p)
            {
                mapping.old_paths.push(old_p.clone());
            }
            if let Some(ref new_p) = new_mapped
                && !mapping.new_paths.contains(new_p)
            {
                mapping.new_paths.push(new_p.clone());
            }
            if let (Some(old_p), Some(new_p)) = (old_mapped, new_mapped) {
                let pair = (old_p, new_p);
                if !mapping.pairs.contains(&pair) {
                    mapping.pairs.push(pair);
                }
            }
        }
        mapping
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

    #[test]
    fn canonical_and_is_under_handle_triple_slash_and_non_posix_paths_safely() {
        assert_eq!(PathFormat::canonical("///CloudNAS/115"), "/CloudNAS/115");
        assert_eq!(
            PathFormat::canonical(r"\\\nas\share\Movies\"),
            "//nas/share/Movies"
        );
        assert_eq!(PathFormat::is_under("E:/Movies/a.mkv", "/"), None);
        assert_eq!(PathFormat::is_under("//nas/share/a.mkv", "/"), None);
        assert_eq!(PathFormat::is_under("foo/bar", "/"), None);
    }

    #[test]
    fn subdirectory_prefix_overrides_work_bidirectionally_under_root_mount() {
        let mounts = vec![mount("/CloudNAS", "/", true)];
        let overrides = parse_prefix_overrides("/CloudNAS/115=>/media/115");
        assert_eq!(
            PathResolver::cloud_path_to_server_paths("/115/Movies/a.mkv", &mounts, &overrides),
            vec!["/media/115/Movies/a.mkv"]
        );
        assert_eq!(
            PathResolver::server_path_to_cloud_path("/media/115/Movies/a.mkv", &mounts, &overrides),
            Some("/115/Movies/a.mkv".into())
        );

        let nested_mounts = vec![mount("/mnt/cd", "/", true)];
        let nested_overrides =
            parse_prefix_overrides("/mnt/cd=>/media\n/mnt/cd/115=>/media/fast115\n");
        assert_eq!(
            PathResolver::cloud_path_to_server_paths(
                "/115/Movies/a.mkv",
                &nested_mounts,
                &nested_overrides,
            ),
            vec!["/media/fast115/Movies/a.mkv"]
        );
        assert_eq!(
            PathResolver::server_path_to_cloud_path(
                "/media/fast115/Movies/a.mkv",
                &nested_mounts,
                &nested_overrides,
            ),
            Some("/115/Movies/a.mkv".into())
        );
    }

    #[test]
    fn cloud_rename_to_server_mapping_pairs_same_mount_only() {
        let mounts = vec![
            mount("/media/m1", "/115/inbox", true),
            mount("/media/m2", "/115/archive", true),
            mount("/media/all", "/115", true),
        ];

        // Cross-mount move: `/115/inbox/a.mkv` -> `/115/archive/a.mkv`.
        // `m1` only sees old, `m2` only sees new, `all` sees both!
        // `old_paths` and `new_paths` both have length 2, so naive zipping would
        // mispair `/media/m1/a.mkv -> /media/m2/a.mkv`. Per-mount pairing must
        // only pair `/media/all/inbox/a.mkv -> /media/all/archive/a.mkv`.
        let mapped = PathResolver::cloud_rename_to_server_mapping(
            "/115/inbox/a.mkv",
            "/115/archive/a.mkv",
            &mounts,
            &[],
        );
        assert_eq!(
            mapped.pairs,
            vec![(
                "/media/all/inbox/a.mkv".to_string(),
                "/media/all/archive/a.mkv".to_string()
            )]
        );
        assert_eq!(
            mapped.old_paths,
            vec![
                "/media/m1/a.mkv".to_string(),
                "/media/all/inbox/a.mkv".to_string()
            ]
        );
        assert_eq!(
            mapped.new_paths,
            vec![
                "/media/m2/a.mkv".to_string(),
                "/media/all/archive/a.mkv".to_string()
            ]
        );
    }
}
