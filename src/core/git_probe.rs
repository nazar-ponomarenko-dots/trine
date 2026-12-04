#[test]
fn probe_git_ops() {
    let dir = std::env::temp_dir().join("trine-git-probe-1");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&dir)
        .arg("init")
        .arg("-q")
        .output();
    println!("spawn: {:?}", out.as_ref().map(|o| o.status));
    if let Ok(o) = out {
        println!("stderr: {}", String::from_utf8_lossy(&o.stderr));
    }
    std::fs::write(dir.join("a.txt"), "x").unwrap();
    let add = std::process::Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["add", "-A"])
        .output()
        .unwrap();
    println!("add: {}", add.status);
    let commit = std::process::Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args([
            "-c",
            "user.name=trine",
            "-c",
            "user.email=trine@local",
            "commit",
            "-q",
            "-m",
            "init",
        ])
        .output()
        .unwrap();
    println!(
        "commit: {} stderr: {}",
        commit.status,
        String::from_utf8_lossy(&commit.stderr)
    );
}
