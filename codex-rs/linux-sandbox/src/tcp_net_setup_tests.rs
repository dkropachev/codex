use super::*;
use codex_protocol::protocol::FileSystemAccessMode;
use codex_protocol::protocol::FileSystemPath;
use codex_protocol::protocol::FileSystemSandboxEntry;
use codex_protocol::protocol::FileSystemSpecialPath;

#[test]
fn minimal_resolver_mount_respects_explicit_denials_and_symlink_targets() {
    let mut policy = FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Minimal,
        },
        FileSystemAccessMode::Read,
    )]);
    let path = Path::new("/etc/resolv.conf");
    let cwd = Path::new("/");
    assert!(resolver_readable(&policy, cwd, path, path).unwrap());
    assert!(!resolver_readable(&policy, cwd, path, Path::new("/private/resolv.conf")).unwrap());
    policy.entries.push(FileSystemSandboxEntry::new(
        codex_utils_absolute_path::AbsolutePathBuf::try_from(path)
            .unwrap()
            .into(),
        FileSystemAccessMode::Deny,
    ));
    assert!(!resolver_readable(&policy, cwd, path, path).unwrap());
}
