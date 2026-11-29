use super::*;
use pretty_assertions::assert_eq;

/// Tilde patterns stay home-relative when Windows sandbox commands start at another cwd.
#[test]
fn windows_cwd_relative_denial_binding_keeps_tilde_patterns_home_relative() {
    let cwd = PathUri::parse("file:///C:/policy/checkout").expect("Windows policy cwd");
    let deny_glob = |pattern: &str| {
        FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry::new(
            FileSystemPath::GlobPattern {
                pattern: pattern.to_owned(),
            },
            FileSystemAccessMode::Deny,
        )])
    };
    for (pattern, expected) in [
        ("~", "~"),
        ("~/", "~/"),
        (r"~\", r"~\"),
        ("~/private/*.env", "~/private/*.env"),
        (r"~\private\*.env", r"~\private\*.env"),
        ("hidden/*.env", r"C:\policy\checkout\hidden\*.env"),
        ("~someone/private", r"C:\policy\checkout\~someone\private"),
        ("D:/absolute/*.env", "D:/absolute/*.env"),
    ] {
        let mut policy = deny_glob(pattern);
        bind_windows_cwd_relative_deny_read_globs(&mut policy, &cwd).expect("bind Windows policy");
        assert_eq!(policy, deny_glob(expected));
    }
}
