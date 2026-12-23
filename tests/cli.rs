//! Runs the binary the way a shell does. Never without a command: that opens the app.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

const FINANCE: &str = env!("CARGO_BIN_EXE_finance-app");

/// A program with its own data folder, without a keyring or a bank connection.
fn isolated(program: &str, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(dir)
        .env("FINANCE_DATA_DIR", dir.join("data"))
        .env("FINANCE_BACKUP_PASSPHRASE", "long enough pass")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("SIMPLEFIN_ACCESS_URL", "")
        // No display either, should a mistake here reach the window.
        .env("XDG_RUNTIME_DIR", dir)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY");
    command
}

/// Runs a command.
fn finance(dir: &Path, args: &[impl AsRef<OsStr>]) -> Output {
    assert!(!args[0].as_ref().is_empty());
    isolated(FINANCE, dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn help_and_version_succeed_without_touching_data() {
    let dir = tempfile::tempdir().unwrap();
    for arg in ["help", "--help", "-h"] {
        let out = finance(dir.path(), &[arg]);
        assert!(out.status.success(), "{arg}");
        assert!(text(&out.stdout).contains("finance-app sync"), "{arg}");
    }
    for arg in ["version", "--version", "-V"] {
        let out = finance(dir.path(), &[arg]);
        assert!(out.status.success(), "{arg}");
        let expected = concat!("finance-app ", env!("CARGO_PKG_VERSION"), "\n");
        assert_eq!(text(&out.stdout), expected, "{arg}");
    }
    assert!(!dir.path().join("data").exists());
}

#[test]
fn unknown_command_and_wrong_arguments_fail() {
    let dir = tempfile::tempdir().unwrap();
    for (args, message) in [
        (&["snyc"][..], "unknown command \"snyc\""),
        (&["import"], "usage: finance-app import"),
        (&["sync", "now"], "usage: finance-app sync"),
        (&["accounts", "--json"], "usage: finance-app accounts"),
        (
            &["export-backup", "a.finbak", "--no-conection"],
            "usage: finance-app export-backup",
        ),
        (
            &["import-backup", "a.finbak", "b.finbak"],
            "usage: finance-app import-backup",
        ),
    ] {
        let out = finance(dir.path(), args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(text(&out.stderr).contains(message), "{args:?}");
    }
    assert!(!dir.path().join("a.finbak").exists());
    assert!(!dir.path().join("data").exists());
}

#[test]
fn export_flag_can_come_before_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let out = finance(
        dir.path(),
        &["export-backup", "--no-connection", "a.finbak"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(dir.path().join("a.finbak").exists());
    assert!(!dir.path().join("--no-connection").exists());
    let out = finance(dir.path(), &["import-backup", "a.finbak"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
}

#[test]
fn file_names_can_have_any_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let name = |bytes: &'static [u8]| OsStr::from_bytes(bytes);
    let csv = "Date,Description,Amount\n11/15/2026,KROGER,-1.00\n";
    for file in [name(b"caf\xe9.csv"), name(b"\xe0.csv")] {
        std::fs::write(dir.path().join(file), csv).unwrap();
        let out = finance(dir.path(), &[name(b"import"), file]);
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    // Each file has its own account, as with other names.
    let out = finance(dir.path(), &["accounts"]);
    assert_eq!(text(&out.stdout).lines().count(), 2);

    let backup = name(b"caf\xe9.finbak");
    let args = [name(b"export-backup"), backup, name(b"--no-connection")];
    let out = finance(dir.path(), &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = finance(dir.path(), &[name(b"import-backup"), backup]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    // Not a panic either.
    let out = finance(dir.path(), &[name(b"\xe9")]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn imported_backup_with_a_category_sync_problem_is_a_success() {
    use finance::{cloud_sync, db, nextcloud::NextcloudAccount};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let config = cloud_sync::Config {
        nextcloud: Some(NextcloudAccount {
            server: "https://cloud.invalid".into(),
            login_name: "me".into(),
            user_id: "me".into(),
            folder: "Finance".into(),
        }),
        ..Default::default()
    };
    config.save(&data).unwrap();
    // Refuses the new id that marks the database as replaced.
    db::open(&db::db_path(&data))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON meta WHEN NEW.key = 'cloud_sync_db'
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .unwrap();
    let out = finance(
        dir.path(),
        &["export-backup", "a.finbak", "--no-connection"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = finance(dir.path(), &["import-backup", "a.finbak"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("previous data saved to"));
    let warning = text(&out.stderr);
    assert!(
        warning.contains("warning: ") && warning.contains("refused"),
        "{warning}"
    );
}

#[test]
fn imported_backup_says_when_the_bank_connection_was_not_saved() {
    use base64::Engine;
    use finance::{backup, db};

    let dir = tempfile::tempdir().unwrap();
    let path = db::db_path(dir.path());
    drop(db::open(&path).unwrap());
    let database = base64::engine::general_purpose::STANDARD.encode(std::fs::read(&path).unwrap());
    let contents = serde_json::json!({
        "version": 1, "created": "", "database": database,
        "simplefin_access_url": "https://user:secret@localhost/simplefin",
    });
    let sealed = backup::encrypt(contents.to_string().as_bytes(), "long enough pass").unwrap();
    std::fs::write(dir.path().join("a.finbak"), sealed).unwrap();
    // There is no keyring here.
    let out = finance(dir.path(), &["import-backup", "a.finbak"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let warning = text(&out.stderr);
    assert!(warning.contains("bank connection"), "{warning}");
    assert!(!warning.contains("secret@"), "{warning}");
}

#[test]
fn passphrase_is_hidden_in_a_terminal() {
    // Types a passphrase in a terminal. Returns what it showed, then its settings.
    let export = |dir: &Path, typed: &[u8]| -> String {
        let line = format!("'{FINANCE}' export-backup a.finbak --no-connection; stty -a");
        let mut terminal = isolated("script", dir)
            .args(["-qc", &line, "/dev/null"])
            .env("SHELL", "/bin/sh")
            .env_remove("FINANCE_BACKUP_PASSPHRASE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = terminal.stdout.take().unwrap();
        let mut shown = Vec::new();
        while !shown.ends_with(b"passphrase: ") {
            let mut byte = [0];
            output.read_exact(&mut byte).unwrap();
            shown.extend(byte);
        }
        let mut keyboard = terminal.stdin.take().unwrap();
        keyboard.write_all(typed).unwrap();
        output.read_to_end(&mut shown).unwrap();
        terminal.wait().unwrap();
        text(&shown)
    };
    let echoes = |shown: &str| shown.split_whitespace().any(|word| word == "echo");

    let dir = tempfile::tempdir().unwrap();
    let shown = export(dir.path(), b"long enough pass\nlong enough pas\n");
    assert!(shown.contains("don't match"), "{shown}");
    assert!(!dir.path().join("a.finbak").exists());
    let shown = export(dir.path(), b"long enough pass\nlong enough pass\n");
    assert!(!shown.contains("long enough"), "{shown}");
    assert!(shown.contains("exported 0 accounts"), "{shown}");
    assert!(echoes(&shown), "{shown}");
    // Not text, so reading it fails.
    let shown = export(dir.path(), b"\xff\n");
    assert!(shown.contains("error: "), "{shown}");
    assert!(echoes(&shown), "{shown}");

    // A pipe still works, with the passphrase that was typed.
    let mut import = isolated(FINANCE, dir.path())
        .args(["import-backup", "a.finbak"])
        .env_remove("FINANCE_BACKUP_PASSPHRASE")
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut pipe = import.stdin.take().unwrap();
    pipe.write_all(b"long enough pass\n").unwrap();
    assert!(import.wait().unwrap().success());
}
