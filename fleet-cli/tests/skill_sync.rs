use std::fs;
use std::process::Command;

fn write_skill(root: &std::path::Path, slug: &str) {
    let dir = root.join(slug);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {slug}\ndescription: test\n---\nBody"),
    )
    .unwrap();
}

#[test]
fn sync_is_dry_run_until_apply_is_explicit() {
    let home = tempfile::tempdir().unwrap();
    write_skill(&home.path().join(".fleet/skills"), "portable");

    // Pin CODEX_HOME into the temp home so the projected Codex root is
    // <home>/.codex/skills and never the ambient real ~/.codex.
    // Create `.claude` and `.codex` so both runtimes count as installed.
    let codex_home = home.path().join(".codex");
    fs::create_dir_all(home.path().join(".claude")).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    let dry = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args(["skill", "sync", "--json"])
        .env("FLEET_HOME", home.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(report["actions"].as_array().unwrap().len(), 2);
    assert!(report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .all(|action| action["action"] == "would-link"));
    assert!(!home.path().join(".claude/skills/portable").exists());
    assert!(!codex_home.join("skills/portable").exists());

    let apply = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args(["skill", "sync", "--apply", "--json"])
        .env("FLEET_HOME", home.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    assert!(home
        .path()
        .join(".claude/skills/portable/SKILL.md")
        .is_file());
    // Codex skills live in $CODEX_HOME/skills (default ~/.codex/skills).
    assert!(codex_home.join("skills/portable/SKILL.md").is_file());
}

#[test]
fn install_detects_codex_and_uses_codex_skill_root() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".codex")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args(["skill", "install"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Codex's Fleet skill installs into ~/.codex/skills, not the legacy
    // ~/.agents/skills.
    assert!(home.path().join(".codex/skills/fleet/SKILL.md").is_file());
    assert!(!home.path().join(".agents/skills/fleet/SKILL.md").exists());
}

#[test]
fn agy_status_adopt_unlink_and_sync_apply() {
    let home = tempfile::tempdir().unwrap();
    let codex_home = home.path().join(".codex");
    fs::create_dir_all(home.path().join(".claude/skills")).unwrap();
    fs::create_dir_all(home.path().join(".gemini/antigravity-cli")).unwrap();
    let agy_skills = home.path().join(".gemini/skills");
    write_skill(&agy_skills, "from-agy");

    // 1) `fleet skill status --json` and table output expose agy native skill.
    let status_json = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args(["skill", "status", "--json"])
        .env("FLEET_HOME", home.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(
        status_json.status.success(),
        "{}",
        String::from_utf8_lossy(&status_json.stderr)
    );
    let items: serde_json::Value = serde_json::from_slice(&status_json.stdout).unwrap();
    let entry = items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["slug"] == "from-agy")
        .expect("from-agy entry should appear in status");
    assert_eq!(entry["state"], "unmanaged");
    assert_eq!(entry["agyManaged"], false);
    assert!(entry["agyPath"].as_str().is_some());

    let status_table = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args(["skill", "status"])
        .env("FLEET_HOME", home.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(status_table.status.success());
    let table_out = String::from_utf8_lossy(&status_table.stdout);
    assert!(table_out.contains("AGY"), "table header should include AGY: {table_out}");
    assert!(table_out.contains("from-agy") && table_out.contains("native"));

    // 2) `fleet skill adopt` adopts the agy skill and projects it to Claude + agy.
    let adopt = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args([
            "skill",
            "adopt",
            agy_skills.join("from-agy").to_str().unwrap(),
            "--json",
        ])
        .env("FLEET_HOME", home.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    assert!(home.path().join(".fleet/skills/from-agy/SKILL.md").is_file());
    assert!(home.path().join(".claude/skills/from-agy/SKILL.md").is_file());
    assert!(agy_skills.join("from-agy/SKILL.md").is_file());
    let adopt_report: serde_json::Value = serde_json::from_slice(&adopt.stdout).unwrap();
    let adopted = adopt_report["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["slug"] == "from-agy")
        .unwrap();
    assert_eq!(adopted["state"], "shared");
    assert_eq!(adopted["claudeManaged"], true);
    assert_eq!(adopted["agyManaged"], true);

    // 3) `fleet skill unlink from-agy --target agy` removes only the agy projection.
    let unlink = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args(["skill", "unlink", "from-agy", "--target", "agy", "--json"])
        .env("FLEET_HOME", home.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(
        unlink.status.success(),
        "{}",
        String::from_utf8_lossy(&unlink.stderr)
    );
    let unlink_action: serde_json::Value = serde_json::from_slice(&unlink.stdout).unwrap();
    assert_eq!(unlink_action["target"], "agy");
    assert!(!agy_skills.join("from-agy").exists());
    assert!(home.path().join(".fleet/skills/from-agy/SKILL.md").is_file());
    assert!(home.path().join(".claude/skills/from-agy/SKILL.md").is_file());

    // 4) `fleet skill sync --apply` restores the agy projection.
    let sync = Command::new(env!("CARGO_BIN_EXE_fleet-cli"))
        .args(["skill", "sync", "--apply", "--json"])
        .env("FLEET_HOME", home.path())
        .env("CODEX_HOME", &codex_home)
        .output()
        .unwrap();
    assert!(
        sync.status.success(),
        "{}",
        String::from_utf8_lossy(&sync.stderr)
    );
    assert!(agy_skills.join("from-agy/SKILL.md").is_file());
    let sync_report: serde_json::Value = serde_json::from_slice(&sync.stdout).unwrap();
    let synced = sync_report["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["slug"] == "from-agy")
        .unwrap();
    assert_eq!(synced["state"], "shared");
    assert_eq!(synced["agyManaged"], true);
}
