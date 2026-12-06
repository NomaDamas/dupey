use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::Path;

pub const DEFAULT_SKIP_DIR_NAMES: &[&str] = &[
    ".git",
    ".svn",
    ".hg",
    ".jikji",
    ".venv",
    "venv",
    "node_modules",
    "bower_components",
    "target",
    "dist",
    "build",
    "__pycache__",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".idea",
    ".vscode",
    ".next",
    ".nuxt",
    ".cache",
    ".gradle",
    "Pods",
];

pub const DEFAULT_SKIP_FILE_NAMES: &[&str] = &[".jikji_agent_map.md", "000_jikji_agent_map.md"];

pub fn skip_set(extra: &[String]) -> HashSet<String> {
    let mut set: HashSet<String> = DEFAULT_SKIP_DIR_NAMES
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    for name in extra {
        if let Some(n) = normalize_dir_name(name) {
            set.insert(n);
        }
    }
    set
}

fn normalize_dir_name(name: &str) -> Option<String> {
    let trimmed = name.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let component = Path::new(trimmed)
        .file_name()
        .unwrap_or_else(|| OsStr::new(trimmed));
    let lower = component.to_string_lossy().to_lowercase();
    if lower.is_empty() {
        None
    } else {
        Some(lower)
    }
}

#[cfg(any(windows, test))]
const WIN_ATTR_OFFLINE: u32 = 0x0000_1000;
#[cfg(any(windows, test))]
const WIN_ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
#[cfg(any(windows, test))]
const WIN_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
#[cfg(any(target_os = "macos", test))]
const MACOS_SF_DATALESS: u32 = 0x4000_0000;
#[cfg(target_os = "macos")]
const MACOS_ONEDRIVE_STUB_XATTR: &[u8] = b"com.microsoft.OneDrive.Macbox.PhData\0";

#[cfg(any(windows, test))]
fn windows_attrs_are_placeholder(attrs: u32) -> bool {
    attrs & (WIN_ATTR_OFFLINE | WIN_ATTR_RECALL_ON_OPEN | WIN_ATTR_RECALL_ON_DATA_ACCESS) != 0
}

#[cfg(any(target_os = "macos", test))]
fn macos_flags_are_placeholder(flags: u32) -> bool {
    flags & MACOS_SF_DATALESS != 0
}

#[cfg(target_os = "macos")]
fn has_onedrive_stub_marker(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: both strings are NUL-terminated and outlive the call; a null
    // buffer with size 0 only asks for the attribute's length.
    let len = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            MACOS_ONEDRIVE_STUB_XATTR.as_ptr().cast(),
            std::ptr::null_mut(),
            0,
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    len >= 0
}

pub fn is_cloud_placeholder(path: &Path, metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let _ = path;
        windows_attrs_are_placeholder(metadata.file_attributes())
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        macos_flags_are_placeholder(metadata.st_flags()) || has_onedrive_stub_marker(path)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (path, metadata);
        false
    }
}

pub fn is_cloud_placeholder_dir(entry: &walkdir::DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        entry
            .metadata()
            .is_ok_and(|m| macos_flags_are_placeholder(m.st_flags()))
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn should_skip_dir(
    file_name: &OsStr,
    is_dir: bool,
    depth: usize,
    skip: &HashSet<String>,
) -> bool {
    if depth == 0 || !is_dir {
        return false;
    }
    skip.contains(&file_name.to_string_lossy().to_lowercase())
}

pub fn should_skip_file(file_name: &OsStr) -> bool {
    let lower = file_name.to_string_lossy().to_lowercase();
    DEFAULT_SKIP_FILE_NAMES.contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn set(extra: &[&str]) -> HashSet<String> {
        skip_set(&extra.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    fn skip(name: &str, is_dir: bool, depth: usize, extra: &[&str]) -> bool {
        should_skip_dir(&OsString::from(name), is_dir, depth, &set(extra))
    }

    #[test]
    fn defaults_skip_vendor_and_vcs() {
        assert!(skip("node_modules", true, 1, &[]));
        assert!(skip("Node_Modules", true, 2, &[]));
        assert!(skip(".git", true, 1, &[]));
        assert!(skip(".jikji", true, 1, &[]));
        assert!(skip(".JIKJI", true, 2, &[]));
        assert!(skip("target", true, 1, &[]));
        assert!(!skip("docs", true, 1, &[]));
        assert!(!skip("my_build_notes", true, 1, &[]));
        assert!(!skip("jikji_notes", true, 1, &[]));
    }

    #[test]
    fn defaults_skip_jikji_root_map_files() {
        assert!(should_skip_file(&OsString::from(".jikji_agent_map.md")));
        assert!(should_skip_file(&OsString::from(".JIKJI_AGENT_MAP.MD")));
        assert!(should_skip_file(&OsString::from("000_JIKJI_AGENT_MAP.md")));
        assert!(should_skip_file(&OsString::from("000_jikji_agent_map.md")));
        assert!(!should_skip_file(&OsString::from("agent_map.md")));
        assert!(!should_skip_file(&OsString::from("notes.md")));
    }

    #[test]
    fn extra_names_merge_case_insensitively() {
        assert!(skip("임시", true, 1, &["임시"]));
        assert!(skip("백업", true, 1, &["./백업/"]));
        assert!(!skip("임시", true, 1, &[]));
    }

    #[test]
    fn root_and_files_are_not_skipped() {
        assert!(!skip("node_modules", true, 0, &[]));
        assert!(!skip("node_modules", false, 1, &[]));
        assert!(!skip("LICENSE.md", false, 2, &[]));
    }

    #[test]
    fn windows_recall_and_offline_attributes_are_placeholders() {
        assert!(windows_attrs_are_placeholder(0x0040_0000));
        assert!(windows_attrs_are_placeholder(0x0040_0000 | 0x20));
        assert!(windows_attrs_are_placeholder(0x0004_0000));
        assert!(windows_attrs_are_placeholder(0x0000_1000));
        assert!(!windows_attrs_are_placeholder(0x20));
        assert!(!windows_attrs_are_placeholder(0x20 | 0x2 | 0x4));
        assert!(!windows_attrs_are_placeholder(0x0008_0000));
        assert!(!windows_attrs_are_placeholder(0));
    }

    #[test]
    fn macos_dataless_flag_is_a_placeholder() {
        assert!(macos_flags_are_placeholder(0x4000_0000));
        assert!(macos_flags_are_placeholder(0x4000_0000 | 0x20));
        assert!(!macos_flags_are_placeholder(0));
        assert!(!macos_flags_are_placeholder(0x0000_8000));
    }

    #[test]
    fn ordinary_local_files_are_not_placeholders() {
        let dir = std::env::temp_dir().join(format!("dupey-skip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.png");
        std::fs::write(&file, b"x").unwrap();
        assert!(!is_cloud_placeholder(
            &file,
            &std::fs::metadata(&file).unwrap()
        ));
        assert!(!is_cloud_placeholder(
            &dir,
            &std::fs::metadata(&dir).unwrap()
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ordinary_local_folders_are_not_placeholder_folders() {
        let dir = std::env::temp_dir().join(format!("dupey-skip-dir-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("child")).unwrap();
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        for entry in walkdir::WalkDir::new(&dir) {
            let entry = entry.unwrap();
            assert!(
                !is_cloud_placeholder_dir(&entry),
                "{}",
                entry.path().display()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_or_dot_extra_names_are_ignored() {
        let s = set(&["", "  ", ".", ".."]);
        assert_eq!(s.len(), DEFAULT_SKIP_DIR_NAMES.len());
    }
}
