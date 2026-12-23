//! Command line for both binaries. No arguments opens the app.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::ops::RangeInclusive;
use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};
use rusqlite::Connection;

use crate::model::format_money;
use crate::simplefin::Bridge;
use crate::{backup, cloud_sync, db, gui, import, sync};

pub fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // File names can have any bytes.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let name = args.first().map_or("".into(), |a| a.to_string_lossy());
    // "connect" and "--connect" both work.
    let cmd = name.trim_start_matches("--");
    let (options, rest): (Vec<&OsString>, Vec<&OsString>) = args
        .iter()
        .skip(1)
        .partition(|a| a.as_encoded_bytes().starts_with(b"--"));
    // Stops on anything `usage` does not have: a misspelled --no-connection would
    // put the bank key in the backup.
    let check = |usage: &str, count: RangeInclusive<usize>, known: &[&str]| -> Result<()> {
        if count.contains(&rest.len()) && options.iter().all(|o| known.iter().any(|k| *o == k)) {
            return Ok(());
        }
        bail!("usage: finance-app {usage}")
    };
    let data_dir = db::data_dir()?;
    let db_path = db::db_path(&data_dir);
    let open = || -> Result<Connection> {
        if let Some(old) = db::adopt_legacy_data(&data_dir)? {
            eprintln!(
                "Moved your data to {}. The old copy in {} can be deleted.",
                data_dir.display(),
                old.display()
            );
        }
        db::open(&db_path)
    };
    match cmd {
        "" if args.is_empty() => {
            // Read once here: some damage only shows then.
            let conn = open().and_then(|conn| {
                db::accounts(&conn)?;
                Ok(conn)
            });
            let conn = conn.inspect_err(|e| {
                // Without a display this fails too, and the error is only printed.
                let _ = gui::show_start_problem(&format!("{e:#}"), &data_dir);
            })?;
            gui::run(conn, db_path, data_dir)
        }
        "sync" => {
            check("sync", 0..=0, &[])?;
            let conn = open()?;
            println!(
                "{}",
                sync::sync_all(&conn, &Bridge::connected()?)?.summary()
            );
            Ok(())
        }
        "connect" => {
            check("connect <simplefin-setup-token>", 1..=1, &[])?;
            println!("{}", sync::connect(&open()?, &rest[0].to_string_lossy())?);
            Ok(())
        }
        "import" => {
            check("import <file> [account-id]", 1..=2, &[])?;
            let account = rest.get(1).map(|a| a.to_string_lossy());
            let r = import::import_file(&open()?, Path::new(rest[0]), account.as_deref())?;
            println!(
                "{}: {} added, {} already present",
                r.account_id, r.added, r.skipped
            );
            Ok(())
        }
        "export-backup" => {
            let known = ["--no-connection"];
            check(
                "export-backup <file.finbak> [--no-connection]",
                1..=1,
                &known,
            )?;
            let (out, include) = (Path::new(rest[0]), options.is_empty());
            let conn = open()?;
            let summary = backup::export(&conn, &data_dir, out, &new_passphrase()?, include)?;
            println!("exported {} to {}", summary.describe(), out.display());
            Ok(())
        }
        "import-backup" => {
            check("import-backup <file.finbak>", 1..=1, &[])?;
            let mut conn = open()?;
            let (summary, safety) =
                backup::import(&mut conn, &data_dir, Path::new(rest[0]), &passphrase()?)?;
            println!(
                "imported {}; previous data saved to {}",
                summary.describe(),
                safety.display()
            );
            if let Some(problem) = &summary.connection_problem {
                eprintln!("warning: {problem}");
            }
            // The data is already replaced, so this must not report a failed import.
            let mut config = cloud_sync::Config::load(&data_dir);
            if let Err(e) = cloud_sync::adopt_database(&conn, &mut config, &data_dir) {
                eprintln!("warning: category sync was not told about the new data: {e:#}");
            }
            Ok(())
        }
        "recategorize" => {
            check("recategorize", 0..=0, &[])?;
            sync::post_process(&open()?)?;
            println!("re-applied transfer detection and rules");
            Ok(())
        }
        "accounts" => {
            check("accounts", 0..=0, &[])?;
            for a in db::accounts(&open()?)? {
                let balance = format_money(a.balance_cents);
                println!("{}\t{} {}\t{balance}", a.id, a.institution, a.name);
            }
            Ok(())
        }
        "version" | "-V" => {
            println!("finance-app {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "help" | "-h" => {
            println!(
                "finance-app                              open the app\n\
                 finance-app connect <token>              connect SimpleFIN Bridge\n\
                 finance-app sync                         sync all banks\n\
                 finance-app import <file> [account-id]   import OFX/QFX/CSV\n\
                 finance-app accounts                     list account ids\n\
                 finance-app recategorize                 re-run rules on all transactions\n\
                 finance-app export-backup <file> [--no-connection]\n\
                 finance-app import-backup <file>         replace all data with a backup\n\
                 finance-app version                      print the version\n\
                 \n\
                 Backup passphrase: FINANCE_BACKUP_PASSPHRASE, or typed when asked.\n\
                 Data folder: {} (override with FINANCE_DATA_DIR)",
                data_dir.display()
            );
            Ok(())
        }
        _ => bail!("unknown command \"{name}\", see finance-app help"),
    }
}

/// `passphrase`, typed twice in a terminal: nobody sees a typo there, and a backup
/// with one can't be opened again.
fn new_passphrase() -> Result<String> {
    let first = passphrase()?;
    let typed =
        std::env::var_os("FINANCE_BACKUP_PASSPHRASE").is_none() && std::io::stdin().is_terminal();
    if typed && ask("Same passphrase again: ")? != first {
        bail!("the passphrases don't match, nothing was exported");
    }
    Ok(first)
}

/// From FINANCE_BACKUP_PASSPHRASE, else typed or piped in.
fn passphrase() -> Result<String> {
    if let Ok(p) = std::env::var("FINANCE_BACKUP_PASSPHRASE") {
        return Ok(p);
    }
    ask("Backup passphrase: ")
}

/// One line from stdin, hidden when typed.
fn ask(prompt: &str) -> Result<String> {
    // `stty` sets the terminal that is its stdin.
    let stty = |mode| Command::new("stty").arg(mode).status();
    let hidden =
        std::io::stdin().is_terminal() && stty("-echo").is_ok_and(|status| status.success());
    eprint!("{prompt}");
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    if hidden {
        let _ = stty("echo");
        // The typed one was hidden too.
        eprintln!();
    }
    read?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}
