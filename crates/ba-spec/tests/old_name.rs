//! tools/check-old-name.sh: no blender-agent, blender_agent or BLENDER_AGENT in the repository
//! outside tools/old-name-allowlist.txt (the product is Baku), and the check itself finds such a
//! line and honours the allowlist.

// The check and its fixture invoke a Unix shell script.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn check(root: &Path) -> Output {
    Command::new("bash")
        .arg(repo().join("tools/check-old-name.sh"))
        .args(["--root"])
        .arg(root)
        .current_dir(root)
        .output()
        .expect("run check-old-name.sh")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn the_repository_uses_the_old_name_only_where_allowlisted() {
    if !repo().join(".git").exists() {
        eprintln!("not a git checkout: nothing to check");
        return;
    }
    let output = check(&repo());
    assert!(output.status.success(), "{}", text(&output));
}

#[test]
fn the_check_finds_the_old_name_and_honours_the_allowlist() {
    let root = std::env::temp_dir().join(format!("ba-old-name-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("tools")).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(&root)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(status.status.success(), "git {args:?}: {}", text(&status));
    };
    git(&["init", "-q"]);
    std::fs::write(root.join("a.md"), "Baku\nsee ~/.blender-agent/logs\n").unwrap();
    std::fs::write(root.join("b.rs"), "let v = \"BLENDER_AGENT_GPU\";\n").unwrap();
    std::fs::write(
        root.join("tools/old-name-allowlist.txt"),
        "# reasons\nb.rs :: BLENDER_AGENT_GPU :: kept for the test\n",
    )
    .unwrap();
    git(&["add", "-A"]);

    let output = check(&root);
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("a.md:2:see ~/.blender-agent/logs"),
        "{}",
        text(&output)
    );
    assert!(!text(&output).contains("b.rs:"), "{}", text(&output));
}
