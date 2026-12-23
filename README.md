# Finance for Linux

Personal finance app in Rust. It shows balances and spending and categorizes transactions automatically.

Also available for [Windows](https://github.com/maxgreene123/finance-app-windows) and [iPhone and Mac](https://github.com/maxgreene123/finance-app-osx). All versions use the same data.

## Setup

1. On [SimpleFIN Bridge](https://bridge.simplefin.org) ($1.50/month), add your banks and create an app connection. Copy the **setup token**.
2. Open Finance, paste the token, and click **Connect**.

The Bridge refreshes about once a day. The first sync fetches the last 44 days. For older history, import OFX, QFX, or CSV files in `[ACCOUNTS]`. When a bank needs a new sign-in, click **Fix**.

## Categories

The first match wins: your manual choice, your rules, transfers, then the built-in rules in `src/categorize/defaults.rs`. When you change a category by hand and other transactions have the same name, Finance offers to make it a rule. Transfers don't count as spending.

Select a category in Transactions to search by name or create a spending category. **Automatic** clears your choice, so the rules decide again. In Rules, select a category to choose its icon, or to rename or delete one you made.

## Look around

Click a category or account on the dashboard to see its transactions. Click a transaction for its details and a note. Search finds names, categories, notes, and amounts, such as `42.17`. `[ACCOUNTS]` charts your net worth over a week to a year; point at the chart to read a day.

| Keys | |
| --- | --- |
| `Ctrl+1` to `Ctrl+5` | Switch panels |
| `Ctrl+F` | Search transactions |
| `Ctrl+R`, `F5` | Sync |
| `Ctrl+,` | Settings |
| `Esc` | Close the dialog, clear the search, or go back to the dashboard |
| `Up`, `Down`, `Enter` | Pick a category |

## Sync between devices

In Settings, select **Connect Nextcloud**, enter your HTTPS server and folder, then approve access in your browser. Use the same folder on Linux, Windows, Mac, and iPhone. You can change it later in Settings. The system keyring stores the app password.

Finance syncs custom categories, icons, rules, and manual transaction categories on launch, after edits and bank updates, and every five minutes. Select **Sync now** to run it immediately. Each device keeps its own bank connection.

Choose **Sync mode** before connecting or change it in Settings. **Two-way** shares edits with all devices. **Download only** applies published values to this device. Choose all devices for the newest change per item, or choose a single device to follow its copy. Local items absent from that copy stay on this device. Each publishing device keeps its own file. Older files show a device ID until the updated publisher syncs.

## Data

Data is in `~/.config/finance-app/finance.db`, an unencrypted SQLite file. Set `FINANCE_DATA_DIR` to use another folder. The SimpleFIN key is in the system keyring.

The window follows the accent colour and glass opacity in hyprland-settings' `settings.json`, and uses the defaults without it.

To move to another computer, click **Export backup** to save a passphrase-encrypted `.finbak` file. On the other computer, click **Import backup**. Importing replaces that computer's data, after saving a copy to `backups/`.

## Command line

Run `finance-app help` for the commands, such as `sync`, `import`, and `export-backup`. The Arch package adds `finance-app` to your PATH. With the Flatpak, run `flatpak run io.github.maxgreene123.Finance help`.

## Develop

```sh
cargo run --release    # app
cargo run -- help      # command line
cargo test
```

Needs `fontconfig`, `libxkbcommon`, `wayland`, `dbus`, `xdg-desktop-portal`, and a Secret Service such as gnome-keyring.

## Build

```sh
./scripts/release.sh                 # dist/Finance.flatpak (needs flatpak-builder)
cd packaging/arch && makepkg -si     # Arch package
```
