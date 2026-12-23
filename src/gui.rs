slint::include_modules!();

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, Utc};
use rusqlite::Connection;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::cloud_sync::{self, SyncFile, SyncMode};
use crate::edits::{self, RuleOffer};
use crate::model::*;
use crate::nextcloud::{self, Nextcloud, NextcloudAccount};
use crate::reports::{self, ChartRange};
use crate::simplefin::{self, Bridge};
use crate::system_theme::{self, Rgb, SystemTheme};
use crate::{backup, categorize, db, import, secrets, sync};

const INTERVAL_HOURS: [i64; 5] = [0, 1, 6, 12, 24];
const DEFAULT_INTERVAL: usize = 2;
const META_INTERVAL: &str = "sync_interval_hours";
/// Wait between automatic bank syncs, so a failing one is not retried every minute.
const AUTO_RETRY: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// Wait after the last keystroke before a search runs.
const SEARCH_DELAY: std::time::Duration = std::time::Duration::from_millis(150);
/// What rows without a category show.
const UNCATEGORIZED: &str = "Uncategorized";
/// Shown when a sync replaced a transaction that is open in a dialog.
const TXN_GONE: &str = "The bank no longer reports this transaction.";

/// The transaction in the details dialog.
struct Details {
    id: String,
    /// The note as last shown or saved, to tell whether it was edited.
    note: String,
}

struct State {
    conn: Connection,
    data_dir: PathBuf,
    /// The day the panels were last filled for.
    today: NaiveDate,
    month: NaiveDate,
    txn_month: NaiveDate,
    categories: Vec<Category>,
    icons: BTreeMap<String, String>,
    category_labels: HashMap<String, SharedString>,
    icon_category: String,
    /// Account filter index → id; 0 is all.
    filter_accounts: Vec<Option<String>>,
    txn_model: Rc<VecModel<TxnRow>>,
    /// Rule offered after a manual pick, and the transaction picked.
    learn: Option<(String, RuleOffer)>,
    details: Option<Details>,
    pending_import: Option<PathBuf>,
    /// Transaction the category picker is open for.
    picker_txn: Option<String>,
    /// Category sync through Nextcloud.
    cloud: cloud_sync::Config,
    peers: BTreeMap<String, String>,
    cloud_busy: bool,
    /// Something changed during a category sync: sync again after it.
    cloud_again: bool,
    cloud_error: Option<String>,
    /// Set to stop a Nextcloud sign-in that waits in the browser.
    login_cancel: Option<Arc<AtomicBool>>,
    /// Minutes since launch, for the periodic category sync.
    ticks: u32,
    /// When the last automatic bank sync started.
    auto_attempt: Option<Instant>,
    /// SQLite's count of changes by other connections, such as `finance-app sync`.
    data_version: i64,
}

/// Minutes between category syncs while the app is open.
const CLOUD_SYNC_MINUTES: u32 = 5;

/// Handle cloned into every UI callback.
#[derive(Clone)]
struct App {
    ui: slint::Weak<AppWindow>,
    st: Rc<RefCell<State>>,
    busy: Arc<AtomicBool>,
    db_path: Rc<PathBuf>,
    /// Waits a moment after an edit, so a run of edits syncs once.
    cloud_timer: Rc<slint::Timer>,
    search_timer: Rc<slint::Timer>,
    /// A file dialog is open.
    choosing: Rc<Cell<bool>>,
    /// A backup is being written; its thread clears this.
    exporting: Arc<AtomicBool>,
}

/// Clears the flag when dropped, so a panic can't leave it set.
struct Running(Arc<AtomicBool>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// `bind!(ui, app, on_x(args) => body, ...)`: one `app` clone per callback.
macro_rules! bind {
    ($ui:ident, $app:ident, $($on:ident($($arg:pat_param),*) => $body:expr),* $(,)?) => {$({
        let $app = $app.clone();
        $ui.$on(move |$($arg),*| $body);
    })*};
}

pub fn run(conn: Connection, db_path: PathBuf, data_dir: PathBuf) -> Result<()> {
    let ui = AppWindow::new()?;
    let today = Local::now().date_naive();
    let this_month = first_of_month(today);
    let txn_model = Rc::new(VecModel::<TxnRow>::default());
    ui.set_txns(ModelRc::from(txn_model.clone()));
    let (cloud, cloud_problem) = cloud_sync::Config::open(&data_dir);
    let app = App {
        ui: ui.as_weak(),
        st: Rc::new(RefCell::new(State {
            conn,
            cloud,
            data_dir,
            today,
            month: this_month,
            txn_month: this_month,
            categories: Vec::new(),
            icons: BTreeMap::new(),
            category_labels: HashMap::new(),
            icon_category: String::new(),
            filter_accounts: vec![None],
            txn_model,
            learn: None,
            details: None,
            pending_import: None,
            picker_txn: None,
            peers: BTreeMap::new(),
            cloud_busy: false,
            cloud_again: false,
            cloud_error: None,
            login_cancel: None,
            ticks: 0,
            auto_attempt: None,
            data_version: 0,
        })),
        busy: Arc::new(AtomicBool::new(false)),
        db_path: Rc::new(db_path),
        cloud_timer: Rc::new(slint::Timer::default()),
        search_timer: Rc::new(slint::Timer::default()),
        choosing: Rc::new(Cell::new(false)),
        exporting: Arc::new(AtomicBool::new(false)),
    };
    // Start panel (dash, accts, txns, rules, set), for screenshots.
    if let Ok(p) = std::env::var("FINANCE_START_PANEL") {
        ui.set_panel(s(p));
    }
    {
        let mut st = app.st.borrow_mut();
        st.load_settings(&ui);
        st.refresh_all(&ui);
        if db::accounts(&st.conn)?.is_empty() && !ui.get_sfin_connected() {
            ui.set_panel(s("welcome"));
        }
    }
    if let Some(e) = cloud_problem {
        show_error(&ui, e);
    }

    bind!(ui, app,
        on_navigated(panel) => app.refresh_panel(&panel),
        on_month_prev() => app.shift_month(-1),
        on_month_next() => app.shift_month(1),
        on_month_today() => app.shift_month(0),
        on_txn_month_prev() => app.shift_txn_month(-1),
        on_txn_month_next() => app.shift_txn_month(1),
        on_txn_month_today() => app.shift_txn_month(0),
        on_open_category(id) => app.open_category(id.into()),
        on_open_account(id) => app.open_account(&id),
        on_all_transactions() => app.open_txns(0, 0),
        on_open_txn(id) => app.open_details(&id),
        on_details_pick_category() => app.details_pick_category(),
        on_details_save_note() => app.ui().set_details_note_saved(app.save_note()),
        on_details_closed() => app.close_details(),
        on_net_range_changed() => app.refresh_panel("accts"),
        on_txn_filters_changed() => app.refresh_txns_soon(),
        on_sync_now() => app.start_sync(),
        on_link_bank() => app.open_bridge("Add banks on SimpleFIN Bridge, then come back and click Sync now."),
        on_relink(_) => app.open_bridge("Fix the connection on SimpleFIN Bridge (usually a new sign-in), then click Sync now."),
        on_open_bridge() => app.open_bridge("Opened SimpleFIN Bridge in your browser."),
        on_toggle_hidden(id) => app.toggle_hidden(&id),
        on_import_file(target) => app.import_file(&target),
        on_pick_category(id) => app.open_picker(&id),
        on_pick_icon() => app.open_icon_picker(),
        on_picker_query_changed() => app.refresh_picker(),
        on_picker_choose(index) => app.picker_choose(index),
        on_picker_accept() => app.picker_accept(),
        on_picker_create() => app.picker_create(),
        on_picker_move(by) => app.picker_move(by),
        on_picker_closed() => app.picker_closed(),
        on_connect_nextcloud() => app.open_nextcloud(),
        on_nextcloud_sign_in() => app.nextcloud_sign_in(),
        on_nextcloud_cancel() => app.nextcloud_cancel(),
        on_change_sync_mode(index) => app.change_sync_mode(index),
        on_cloud_sync_now() => app.cloud_sync(),
        on_change_cloud_folder() => app.open_cloud_folder(),
        on_save_cloud_folder() => app.set_cloud_folder(),
        on_stop_cloud_sync() => app.stop_cloud_sync(),
        on_learn_accept() => app.learn_accept(),
        on_learn_dismiss() => app.learn_dismiss(),
        on_add_rule() => app.add_rule(),
        on_delete_rule(id) => app.delete_rule(id.into()),
        on_reapply_rules() => app.reapply_rules(),
        on_add_category() => app.add_category(),
        on_rename_category() => app.rename_category(),
        on_category_picked() => app.st.borrow().show_picked_category(&app.ui()),
        on_delete_category() => app.delete_category(),
        on_interval_changed() => app.save_interval(),
        on_connect_simplefin() => app.connect_simplefin(),
        on_disconnect_simplefin() => app.disconnect_simplefin(),
        on_export_backup() => app.export_backup(),
        on_import_backup() => app.import_backup(),
        on_cancel_import() => app.cancel_import(),
        on_confirm_import() => app.confirm_import(),
        on_reset_app() => app.reset_app(),
        on_open_data_folder() => app.open_data_folder(),
        on_export_csv() => app.export_csv(),
    );

    // Auto sync at launch if due, then checked every minute.
    app.auto_sync();
    let timer = slint::Timer::default();
    {
        let app = app.clone();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(60),
            move || app.tick(),
        );
    }

    let _theme_timer = follow_system_theme(&ui);

    ui.show()?;
    app.cloud_sync();
    slint::run_event_loop()?;
    // The window can close over an open note.
    app.save_note();
    // An edit just before closing has no sync yet.
    let recorded = app.record_edits();
    let hidden = ui.hide();
    // Leaving now would cut the backup file short.
    while app.exporting.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    recorded?;
    Ok(hidden?)
}

/// A window with the reason the app can't start. Without one, a start from the launcher
/// would do nothing at all.
pub fn show_start_problem(problem: &str, data_dir: &Path) -> Result<()> {
    let ui = StartProblem::new()?;
    ui.set_problem(s(problem));
    ui.set_folder(s(data_dir.display().to_string()));
    let dir = data_dir.to_path_buf();
    ui.on_open_folder(move || {
        let _ = reveal_in_file_manager(&dir);
    });
    ui.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    Ok(ui.run()?)
}

/// Applies the desktop theme now, then again within a second of a change, for
/// as long as the returned timer lives.
fn follow_system_theme(ui: &AppWindow) -> slint::Timer {
    let path = system_theme::settings_path();
    let mut current = SystemTheme::load(&path);
    apply_theme(ui, &current);
    let timer = slint::Timer::default();
    let weak = ui.as_weak();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_secs(1),
        move || {
            let theme = SystemTheme::load(&path);
            if theme != current
                && let Some(ui) = weak.upgrade()
            {
                apply_theme(&ui, &theme);
                current = theme;
            }
        },
    );
    timer
}

fn apply_theme(ui: &AppWindow, theme: &SystemTheme) {
    let color = |[r, g, b]: Rgb| slint::Color::from_rgb_u8(r, g, b);
    let global = ui.global::<Theme>();
    global.set_glass_opacity(theme.glass_opacity as f32);
    global.set_accent(color(theme.accent));
    global.set_accent_text(color(theme.accent_text));
    global.set_accent_on_glass(color(theme.accent_on_glass));
}

impl App {
    fn ui(&self) -> AppWindow {
        self.ui.unwrap()
    }

    fn syncing(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn refresh_all(&self) {
        self.st.borrow_mut().refresh_all(&self.ui());
    }

    /// On opening a panel: only its ages and the bar go stale, since every change
    /// refreshes all panels.
    fn refresh_panel(&self, panel: &str) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let result = st.refresh_bar(&ui).and_then(|_| match panel {
            "dash" => st.refresh_dashboard(&ui),
            "accts" => st.refresh_accounts(&ui),
            _ => Ok(()),
        });
        if let Err(e) = result {
            show_error(&ui, e);
        }
    }

    /// Shows a file dialog without blocking the window, then runs `then` with the
    /// chosen path. One dialog at a time.
    fn choose(
        &self,
        dialog: rfd::AsyncFileDialog,
        save: bool,
        then: impl FnOnce(&App, PathBuf) + 'static,
    ) {
        if self.choosing.replace(true) {
            return;
        }
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let file = if save {
                dialog.save_file().await
            } else {
                dialog.pick_file().await
            };
            app.choosing.set(false);
            if let Some(file) = file {
                then(&app, file.path().to_path_buf());
            }
        });
    }

    /// For another month, filter, or search: starts at the top of the new list.
    fn refresh_txns(&self) {
        let ui = self.ui();
        self.search_timer.stop();
        if let Err(e) = self.st.borrow().refresh_txns(&ui) {
            show_error(&ui, e);
        }
        ui.invoke_txns_to_top();
    }

    /// Refreshes once typing pauses: a search reads every transaction.
    fn refresh_txns_soon(&self) {
        let app = self.clone();
        self.search_timer
            .start(slint::TimerMode::SingleShot, SEARCH_DELAY, move || {
                app.refresh_txns()
            });
    }

    /// 0 goes back to the current month.
    fn shift_month(&self, n: i32) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        st.month = shifted(st.month, n);
        if let Err(e) = st.refresh_dashboard(&ui) {
            show_error(&ui, e);
        }
    }

    fn shift_txn_month(&self, n: i32) {
        {
            let mut st = self.st.borrow_mut();
            st.txn_month = shifted(st.txn_month, n);
        }
        self.refresh_txns();
    }

    /// Transactions of the dashboard's month, filtered by list positions: 0 is all.
    fn open_txns(&self, account: usize, category: usize) {
        let ui = self.ui();
        {
            let mut st = self.st.borrow_mut();
            st.txn_month = st.month;
        }
        ui.set_search(s(""));
        ui.set_account_filter(account as i32);
        ui.set_category_filter(category as i32);
        ui.invoke_go(s("txns"));
        self.refresh_txns();
    }

    /// `id` 0 is uncategorized.
    fn open_category(&self, id: i64) {
        let category = self.st.borrow().category_index(id);
        match category {
            _ if id == 0 => self.open_txns(0, 1),
            Some(i) => self.open_txns(0, i + 2),
            None => {}
        }
    }

    fn open_account(&self, id: &str) {
        let account = {
            let st = self.st.borrow();
            st.filter_accounts
                .iter()
                .position(|a| a.as_deref() == Some(id))
        };
        if let Some(i) = account {
            self.open_txns(i, 0);
        }
    }

    fn tick(&self) {
        let ui = self.ui();
        let cloud_due = {
            let mut st = self.st.borrow_mut();
            let today = Local::now().date_naive();
            if today != st.today {
                // A panel on the current month moves along with it.
                let (old, new) = (first_of_month(st.today), first_of_month(today));
                if st.month == old {
                    st.month = new;
                }
                if st.txn_month == old {
                    st.txn_month = new;
                }
                st.today = today;
                st.refresh_all(&ui);
            } else if st.read_data_version() != st.data_version {
                st.refresh_all(&ui);
            }
            let _ = st.refresh_bar(&ui);
            st.show_cloud(&ui);
            st.ticks += 1;
            st.ticks.is_multiple_of(CLOUD_SYNC_MINUTES)
        };
        // A bank sync runs a category sync when it finishes.
        if !self.auto_sync() && cloud_due {
            self.cloud_sync();
        }
    }

    /// Starts a bank sync if one is due and SimpleFIN is connected; true if it started.
    /// After a failure, the next try waits `AUTO_RETRY`.
    fn auto_sync(&self) -> bool {
        if self.syncing() {
            return false;
        }
        {
            let mut st = self.st.borrow_mut();
            if st.auto_attempt.is_some_and(|t| t.elapsed() < AUTO_RETRY)
                || !sync_due(&st.conn, self.ui().get_interval_index())
            {
                return false;
            }
            st.auto_attempt = Some(Instant::now());
        }
        if !matches!(Bridge::from_settings(), Ok(Some(_))) {
            return false;
        }
        self.start_sync();
        true
    }

    /// Runs `job` on a thread with its own connection; reports on the UI thread.
    fn spawn_job<F>(&self, label: &str, job: F)
    where
        F: FnOnce(&Connection) -> Result<String> + Send + 'static,
    {
        let ui = self.ui();
        if self.busy.swap(true, Ordering::SeqCst) {
            show_progress(&ui, "Already syncing…");
            return;
        }
        ui.set_busy(true);
        // Shows the bar's sync label as syncing; a caller may still hold the state.
        if let Ok(st) = self.st.try_borrow() {
            let _ = st.refresh_bar(&ui);
        }
        show_progress(&ui, label);
        let db_path = self.db_path.to_path_buf();
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let result = background(move || db::open(&db_path).and_then(|conn| job(&conn))).await;
            app.busy.store(false, Ordering::SeqCst);
            let ui = app.ui();
            ui.set_busy(false);
            report(&ui, result);
            app.refresh_all();
            // Category choices from other devices can be for transactions that just arrived.
            app.cloud_sync();
        });
    }

    fn start_sync(&self) {
        self.spawn_job("Syncing with SimpleFIN…", |conn| {
            let report = sync::sync_all(conn, &Bridge::connected()?)?;
            Ok(format!("Sync done · {}", report.summary()))
        });
    }

    fn open_bridge(&self, msg: &str) {
        let ui = self.ui();
        match webbrowser::open(simplefin::BRIDGE_URL) {
            Ok(()) => show_info(&ui, msg),
            Err(e) => show_error(
                &ui,
                format!("could not open {}: {e}", simplefin::BRIDGE_URL),
            ),
        }
    }

    fn toggle_hidden(&self, id: &str) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let result = db::account(&st.conn, id)
            .and_then(|a| a.context("account not found"))
            .and_then(|a| db::set_account_hidden(&st.conn, &a.id, !a.hidden));
        if let Err(e) = result {
            show_error(&ui, e);
        }
        st.refresh_all(&ui);
    }

    fn import_file(&self, target: &str) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Import transactions")
            .add_filter("Bank files", &["ofx", "qfx", "qbo", "csv"]);
        let target = target.to_string();
        self.choose(dialog, false, move |app, path| {
            let ui = app.ui();
            if app.syncing() {
                show_error(&ui, "Wait for the sync to finish, then try again.");
                return;
            }
            {
                let mut st = app.st.borrow_mut();
                let target = (!target.is_empty()).then_some(target.as_str());
                report(
                    &ui,
                    import::import_file(&st.conn, &path, target).map(|r| {
                        format!(
                            "Imported {}: {} added, {} already present.",
                            path.display(),
                            r.added,
                            r.skipped
                        )
                    }),
                );
                st.refresh_all(&ui);
            }
            app.schedule_cloud_sync();
        });
    }

    fn learn_accept(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        if let Some((_, offer)) = st.learn.take() {
            report(
                &ui,
                categorize::add_contains_rule(&st.conn, &offer.pattern, offer.category_id).map(
                    |_| {
                        format!(
                            "Rule added for \"{}\" · {} moved.",
                            offer.pattern,
                            count(offer.others, "other transaction")
                        )
                    },
                ),
            );
        }
        st.refresh_all(&ui);
        self.schedule_cloud_sync();
    }

    fn learn_dismiss(&self) {
        let mut st = self.st.borrow_mut();
        st.learn = None;
        st.show_offer(&self.ui());
    }

    fn add_rule(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let pattern = ui.get_rule_pattern().trim().to_string();
        let Some(cat) = st.categories.get(ui.get_rule_category() as usize).cloned() else {
            return;
        };
        if pattern.is_empty() {
            show_error(&ui, "Enter text the description should contain.");
            return;
        }
        match categorize::add_contains_rule(&st.conn, &pattern, cat.id) {
            Ok(n) => {
                show_info(
                    &ui,
                    format!("Rule added · {} updated.", count(n, "transaction")),
                );
                ui.set_rule_pattern(s(""));
            }
            Err(e) => show_error(&ui, e),
        }
        st.refresh_all(&ui);
        self.schedule_cloud_sync();
    }

    fn delete_rule(&self, id: i64) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let result = db::delete_rule(&st.conn, id).and_then(|_| categorize::apply_all(&st.conn));
        report(
            &ui,
            result.map(|n| format!("Rule deleted · {} updated.", count(n, "transaction"))),
        );
        st.refresh_all(&ui);
        self.schedule_cloud_sync();
    }

    fn reapply_rules(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        report(
            &ui,
            sync::post_process(&st.conn)
                .map(|_| "Rules re-applied. Categories you set by hand were kept."),
        );
        st.refresh_all(&ui);
    }

    fn add_category(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let name = ui.get_category_name().trim().to_string();
        if name.is_empty() {
            return;
        }
        let kind = [
            CategoryKind::Expense,
            CategoryKind::Income,
            CategoryKind::Transfer,
        ][ui.get_category_kind().clamp(0, 2) as usize];
        match db::create_category(&st.conn, &name, kind) {
            Ok(_) => {
                show_info(&ui, format!("Category \"{name}\" added."));
                ui.set_category_name(s(""));
            }
            Err(e) => show_error(&ui, e),
        }
        st.refresh_all(&ui);
        self.schedule_cloud_sync();
    }

    fn rename_category(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let name = ui.get_category_name().trim().to_string();
        let Some(cat) = st.categories.get(ui.get_category_pick() as usize).cloned() else {
            return;
        };
        if name.is_empty() {
            show_error(&ui, "Type the new name in the Category name field first.");
            return;
        }
        match db::rename_category(&st.conn, cat.id, &name) {
            Ok(()) => {
                show_info(&ui, format!("Renamed \"{}\" to \"{name}\".", cat.name));
                ui.set_category_name(s(""));
            }
            Err(e) => show_error(&ui, e),
        }
        st.refresh_all(&ui);
        self.schedule_cloud_sync();
    }

    /// The first click shows what goes with the category, the second deletes it.
    fn delete_category(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let Some(cat) = st.categories.get(ui.get_category_pick() as usize).cloned() else {
            return;
        };
        if !ui.get_confirm_delete_category() {
            match edits::category_usage(&st.conn, cat.id) {
                Ok((txns, rules)) => {
                    ui.set_delete_category_text(s(delete_warning(&cat.name, txns, rules)));
                    ui.set_confirm_delete_category(true);
                }
                Err(e) => show_error(&ui, e),
            }
            return;
        }
        report(
            &ui,
            edits::delete_category(&st.conn, cat.id)
                .map(|()| format!("Category \"{}\" deleted.", cat.name)),
        );
        st.refresh_all(&ui);
        self.schedule_cloud_sync();
    }

    fn save_interval(&self) {
        let ui = self.ui();
        let hours = INTERVAL_HOURS
            .get(ui.get_interval_index() as usize)
            .unwrap_or(&INTERVAL_HOURS[DEFAULT_INTERVAL]);
        let st = self.st.borrow();
        match db::meta_set(&st.conn, META_INTERVAL, &hours.to_string()) {
            Ok(()) => show_info(&ui, "Sync setting saved."),
            Err(e) => {
                // Back to the saved choice, which still applies.
                st.show_interval(&ui);
                show_error(&ui, e);
            }
        }
    }

    fn connect_simplefin(&self) {
        let ui = self.ui();
        let token = ui.get_setup_token().trim().to_string();
        if token.is_empty() {
            show_error(&ui, "Paste the setup token from SimpleFIN Bridge first.");
            return;
        }
        let weak = self.ui.clone();
        self.spawn_job("Connecting to SimpleFIN…", move |conn| {
            let key = || secrets::get(secrets::SIMPLEFIN_ACCESS_URL).ok().flatten();
            let old_key = key();
            let result = sync::connect(conn, &token);
            // The key can be saved even when the first sync after it fails, and a bad
            // token leaves the old key in place.
            let new_key = key();
            let connected = new_key.is_some();
            // Without a new key the same token can still be good.
            let used = result.is_ok() || new_key != old_key;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_sfin_connected(connected);
                if used {
                    ui.set_setup_token(s(""));
                }
                if connected && ui.get_panel() == "welcome" {
                    ui.set_panel(s("dash"));
                }
            });
            result
        });
    }

    fn disconnect_simplefin(&self) {
        let ui = self.ui();
        if !ui.get_confirm_disconnect() {
            ui.set_confirm_disconnect(true);
            show_info(
                &ui,
                "Click Confirm disconnect to remove the SimpleFIN access key. Your saved data stays.",
            );
            return;
        }
        ui.set_confirm_disconnect(false);
        match secrets::delete(secrets::SIMPLEFIN_ACCESS_URL) {
            Ok(()) => {
                ui.set_sfin_connected(false);
                show_info(
                    &ui,
                    "Disconnected. To reconnect, create a new setup token on SimpleFIN Bridge.",
                );
            }
            Err(e) => show_error(&ui, e),
        }
    }

    fn export_backup(&self) {
        let ui = self.ui();
        let pass = ui.get_backup_passphrase().to_string();
        if pass.chars().count() < backup::MIN_PASSPHRASE {
            show_error(
                &ui,
                format!(
                    "Enter a passphrase of at least {} characters first.",
                    backup::MIN_PASSPHRASE
                ),
            );
            return;
        }
        let name = format!(
            "finance-backup-{}.{}",
            Local::now().format("%Y-%m-%d"),
            backup::EXTENSION
        );
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Export backup")
            .set_file_name(&name)
            .add_filter("Finance backup", &[backup::EXTENSION]);
        self.choose(dialog, true, move |app, path| app.write_backup(path, pass));
    }

    /// On a thread with its own connection: deriving the key takes a moment.
    fn write_backup(&self, path: PathBuf, pass: String) {
        let ui = self.ui();
        if self.exporting.swap(true, Ordering::SeqCst) {
            return;
        }
        ui.set_exporting(true);
        show_progress(&ui, "Exporting backup…");
        let running = Running(self.exporting.clone());
        let db_path = self.db_path.to_path_buf();
        let data_dir = self.st.borrow().data_dir.clone();
        let include_connection = ui.get_include_connection();
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let out = path.clone();
            let result = background(move || {
                let _running = running;
                let conn = db::open(&db_path)?;
                backup::export(&conn, &data_dir, &out, &pass, include_connection)
            })
            .await;
            let ui = app.ui();
            ui.set_exporting(false);
            report(
                &ui,
                result.map(|summary| {
                    format!(
                        "Exported {} to {}. Keep the file and passphrase private: together they unlock your bank data.",
                        summary.describe(),
                        path.display()
                    )
                }),
            );
        });
    }

    /// Why the database can't be replaced or deleted now, if it is in use.
    fn in_use(&self) -> Option<&'static str> {
        if self.syncing() {
            Some("Wait for the sync to finish, then try again.")
        } else if self.exporting.load(Ordering::SeqCst) {
            Some("Wait for the backup to finish, then try again.")
        } else {
            None
        }
    }

    fn import_backup(&self) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Import backup")
            .add_filter("Finance backup", &[backup::EXTENSION]);
        self.choose(dialog, false, |app, path| {
            let ui = app.ui();
            let name = path
                .file_name()
                .map_or_default(|n| n.to_string_lossy().to_string());
            app.st.borrow_mut().pending_import = Some(path);
            ui.set_import_pending(s(name));
            show_info(
                &ui,
                "Enter the backup's passphrase, then click Confirm import.",
            );
        });
    }

    fn cancel_import(&self) {
        self.st.borrow_mut().pending_import = None;
        let ui = self.ui();
        ui.set_import_pending(s(""));
        show_info(&ui, "Import cancelled. Nothing changed.");
    }

    fn confirm_import(&self) {
        let ui = self.ui();
        if let Some(reason) = self.in_use() {
            show_error(&ui, reason);
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            let Some(path) = st.pending_import.clone() else {
                return;
            };
            let pass = ui.get_backup_passphrase().to_string();
            let data_dir = st.data_dir.clone();
            match backup::import(&mut st.conn, &data_dir, &path, &pass) {
                Ok((summary, safety)) => {
                    let st = &mut *st;
                    if let Err(e) = cloud_sync::adopt_database(&st.conn, &mut st.cloud, &data_dir) {
                        st.cloud_error = Some(format!("{e:#}"));
                    }
                    st.forget_database(&ui);
                    if ui.get_panel() == "welcome" {
                        ui.set_panel(s("dash"));
                    }
                    let done = format!(
                        "Imported {}. Your previous data was saved to {}.",
                        summary.describe(),
                        safety.display()
                    );
                    match &summary.connection_problem {
                        Some(problem) => show_error(&ui, format!("{done} {problem}")),
                        None => show_info(&ui, done),
                    }
                }
                Err(e) => show_error(&ui, e),
            }
        }
        if let Ok(v) = secrets::get(secrets::SIMPLEFIN_ACCESS_URL) {
            ui.set_sfin_connected(v.is_some());
        }
        self.refresh_all();
        self.schedule_cloud_sync();
    }

    fn reset_app(&self) {
        let ui = self.ui();
        if !ui.get_confirm_reset() {
            ui.set_confirm_reset(true);
            show_info(
                &ui,
                "This deletes all data on this computer. Click Yes, delete all data to continue.",
            );
            return;
        }
        ui.set_confirm_reset(false);
        if let Some(reason) = self.in_use() {
            show_error(&ui, reason);
            return;
        }
        let mut st = self.st.borrow_mut();
        // Stop syncing first, so the other devices' categories don't come back.
        self.cloud_timer.stop();
        st.stop_cloud_sync();
        let result = (|| -> Result<()> {
            let data_dir = st.data_dir.clone();
            if db::reset(&mut st.conn, &data_dir, true).is_ok() {
                return secrets::delete(secrets::SIMPLEFIN_ACCESS_URL);
            }
            // A damaged database can't be emptied. Close it before deleting it.
            st.conn = db::open_in_memory()?;
            let wiped = db::wipe_files(&data_dir, true)
                .and_then(|_| secrets::delete(secrets::SIMPLEFIN_ACCESS_URL));
            // Reopen even after a failure, or edits would go to the in-memory database.
            st.conn = db::open(&self.db_path)?;
            wiped
        })();
        st.auto_attempt = None;
        ui.set_setup_token(s(""));
        ui.set_rule_pattern(s(""));
        ui.set_category_name(s(""));
        st.forget_database(&ui);
        st.refresh_all(&ui);
        match result {
            Ok(()) => {
                ui.set_panel(s("welcome"));
                show_info(
                    &ui,
                    "All data was deleted. Finance is back to its first-run state.",
                );
            }
            Err(e) => show_error(&ui, e),
        }
    }

    fn open_data_folder(&self) {
        let ui = self.ui();
        let dir = self.st.borrow().data_dir.clone();
        report(
            &ui,
            reveal_in_file_manager(&dir).map(|_| format!("Opened {}", dir.display())),
        );
    }

    fn export_csv(&self) {
        let dialog = rfd::AsyncFileDialog::new().set_file_name("transactions.csv");
        self.choose(dialog, true, |app, path| {
            let result = export_csv(&app.st.borrow().conn, &path);
            report(
                &app.ui(),
                result.map(|n| {
                    format!(
                        "Exported {} to {}.",
                        count(n, "transaction"),
                        path.display()
                    )
                }),
            );
        });
    }

    // Category picker

    fn open_picker(&self, txn_id: &str) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let txn = match db::txn(&st.conn, txn_id) {
            Ok(Some(t)) => t,
            Ok(None) => return,
            Err(e) => return show_error(&ui, e),
        };
        st.picker_txn = Some(txn.id.clone());
        ui.set_picker_title(s(format!(
            "Category for {}",
            categorize::display_name(&txn)
        )));
        ui.set_picker_query(s(""));
        st.refresh_picker(&ui, "category");
        ui.set_dialog(s("category"));
    }

    fn open_icon_picker(&self) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let Some(category) = st.categories.get(ui.get_category_pick() as usize) else {
            return;
        };
        st.icon_category = category.name.clone();
        ui.set_picker_title(s(format!("Icon for {}", st.icon_category)));
        ui.set_picker_query(s(""));
        st.refresh_picker(&ui, "icon");
        ui.set_dialog(s("icon"));
    }

    fn refresh_picker(&self) {
        let ui = self.ui();
        self.st.borrow().refresh_picker(&ui, &ui.get_dialog());
    }

    /// Up and Down in the picker, starting from the current value.
    fn picker_move(&self, by: i32) {
        let ui = self.ui();
        let headers: Vec<bool> = ui.get_picker_rows().iter().map(|r| r.header).collect();
        let place = |i: i32| usize::try_from(i).ok();
        let from = place(ui.get_picker_highlight()).or(place(ui.get_picker_current()));
        if let Some(row) = step_row(&headers, from, by) {
            ui.set_picker_highlight(row as i32);
        }
    }

    fn picker_closed(&self) {
        self.st.borrow_mut().leave_picker(&self.ui());
    }

    /// `index`: 0 is Automatic, else the category's place in the list plus one.
    fn picker_choose(&self, index: i32) {
        let ui = self.ui();
        {
            let mut st = self.st.borrow_mut();
            if ui.get_dialog() == "icon" {
                let symbol = if index == 0 {
                    None
                } else {
                    let Some(&(symbol, _, _)) = crate::icons::ICONS.get((index - 1) as usize)
                    else {
                        return;
                    };
                    Some(symbol)
                };
                if let Err(e) = cloud_sync::set_icon(&st.conn, &st.icon_category, symbol) {
                    close_dialog(&ui);
                    return show_error(&ui, e);
                }
                close_dialog(&ui);
                st.refresh_all(&ui);
                self.schedule_cloud_sync();
                return;
            }
            let Some(txn_id) = st.picker_txn.take() else {
                return;
            };
            if let Err(e) = st.set_category(&ui, &txn_id, index) {
                show_error(&ui, e);
            }
            st.leave_picker(&ui);
        }
        self.schedule_cloud_sync();
    }

    /// Enter: the highlighted row, else a new category. Nothing is highlighted until
    /// something is typed or an arrow key is pressed.
    fn picker_accept(&self) {
        let ui = self.ui();
        let row = usize::try_from(ui.get_picker_highlight())
            .ok()
            .and_then(|i| ui.get_picker_rows().row_data(i));
        match row {
            Some(row) => self.picker_choose(row.index),
            None if ui.get_picker_can_create() => self.picker_create(),
            None => {}
        }
    }

    /// Adds a spending category named like the search, and picks it.
    fn picker_create(&self) {
        let ui = self.ui();
        let name = ui.get_picker_query().trim().to_string();
        if name.is_empty() {
            return;
        }
        let index = {
            let mut st = self.st.borrow_mut();
            if let Err(e) = db::create_category(&st.conn, &name, CategoryKind::Expense) {
                st.leave_picker(&ui);
                return show_error(&ui, e);
            }
            st.refresh_all(&ui);
            st.categories
                .iter()
                .position(|c| c.name == name)
                .map_or(0, |p| p as i32 + 1)
        };
        self.picker_choose(index);
    }

    // Transaction details

    fn open_details(&self, id: &str) {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let note = match db::txn(&st.conn, id) {
            // The field has one line. The line breaks stay unless the note is edited.
            Ok(Some(t)) => one_line(&t.notes.unwrap_or_default()),
            Ok(None) => return show_error(&ui, TXN_GONE),
            Err(e) => return show_error(&ui, e),
        };
        ui.set_details_note(s(&note));
        ui.set_details_note_saved(false);
        ui.set_dialog_error(s(""));
        st.details = Some(Details {
            id: id.to_string(),
            note,
        });
        st.show_offer(&ui);
        match st.refresh_details(&ui) {
            Ok(()) => ui.set_dialog(s("txn")),
            Err(e) => {
                st.details = None;
                show_error(&ui, e);
            }
        }
    }

    /// Saves the note if it was edited. False if that failed, with the reason in the dialog.
    fn save_note(&self) -> bool {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let Some(details) = &mut st.details else {
            return true;
        };
        let note = ui.get_details_note().trim().to_string();
        if note != details.note.trim() {
            match db::set_txn_note(&st.conn, &details.id, &note) {
                Ok(true) => details.note = note,
                Ok(false) => {
                    st.close_gone(&ui);
                    return false;
                }
                Err(e) => {
                    ui.set_dialog_error(s(format!("could not save the note: {e:#}")));
                    return false;
                }
            }
            // The rows' note marks.
            if let Err(e) = st
                .refresh_txns(&ui)
                .and_then(|()| st.refresh_dashboard(&ui))
            {
                show_error(&ui, e);
            }
        }
        ui.set_dialog_error(s(""));
        true
    }

    fn close_details(&self) {
        let ui = self.ui();
        // The second time, close without the note that can't be saved.
        let failed = !ui.get_dialog_error().is_empty();
        if self.save_note() || failed {
            self.st.borrow_mut().details = None;
            close_dialog(&ui);
        }
    }

    fn details_pick_category(&self) {
        let id = self.st.borrow().details.as_ref().map(|d| d.id.clone());
        if let Some(id) = id
            && self.save_note()
        {
            self.open_picker(&id);
        }
    }

    // Sync between devices

    /// Syncs a moment after an edit, so a run of edits syncs once.
    fn schedule_cloud_sync(&self) {
        let app = self.clone();
        self.cloud_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_secs(2),
            move || app.cloud_sync(),
        );
    }

    fn record_edits(&self) -> Result<()> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        // Until the first sync has read the other files, an old choice looks like a new one.
        if st.cloud.database.is_none() {
            return Ok(());
        }
        cloud_sync::record_edits(&st.conn, &mut st.cloud, &st.data_dir)
    }

    /// Shares category edits with the other devices: reads their files, merges
    /// on the UI thread, then uploads this PC's file. Does nothing when sync is off.
    fn cloud_sync(&self) {
        let ui = self.ui();
        // First, so edits made offline or signed out keep their own time.
        let recorded = self.record_edits();
        let (client, skip, two_way) = {
            let mut st = self.st.borrow_mut();
            let Some(account) = st.cloud.nextcloud.clone() else {
                return;
            };
            if st.cloud_busy {
                st.cloud_again = true;
                return;
            }
            match recorded.and_then(|()| nextcloud_client(account)) {
                Ok(client) => {
                    st.cloud_busy = true;
                    st.show_cloud(&ui);
                    // The first sync also reads the file this device wrote before it stopped.
                    let skip = match st.cloud.database {
                        Some(_) => st.cloud.device.clone(),
                        None => String::new(),
                    };
                    (client, skip, st.cloud.mode == SyncMode::TwoWay)
                }
                Err(e) => {
                    st.cloud_error = Some(format!("{e:#}"));
                    return st.show_cloud(&ui);
                }
            }
        };
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let account = client.account.clone();
            let reader = client.clone();
            let result = match background(move || reader.read(&skip, two_way)).await {
                Ok(remote) => match app.merge_cloud(&account, &remote, client.clock_ahead()) {
                    Ok(Some(file)) => background(move || client.write(&file)).await,
                    Ok(None) => Ok(()),
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            app.finish_cloud_sync(&account, result);
        });
    }

    /// On the UI thread, so no edit lands between reading and applying.
    fn merge_cloud(
        &self,
        account: &NextcloudAccount,
        remote: &[SyncFile],
        clock_ahead: i64,
    ) -> Result<Option<SyncFile>> {
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        if st.cloud.nextcloud.as_ref() != Some(account) {
            bail!("sync settings changed");
        }
        st.cloud.clock_ahead = clock_ahead;
        st.peers = remote
            .iter()
            .filter(|f| f.device != st.cloud.device)
            .map(|f| {
                (
                    f.device.clone(),
                    f.platform.clone().unwrap_or_else(|| "Device".into()),
                )
            })
            .collect();
        let (file, changed) = cloud_sync::sync_with(&st.conn, &mut st.cloud, remote, |config| {
            config.save(&st.data_dir)
        })?;
        st.cloud.save(&st.data_dir)?;
        if changed {
            st.refresh_all(&ui);
        }
        Ok(file)
    }

    fn finish_cloud_sync(&self, account: &NextcloudAccount, result: Result<()>) {
        let ui = self.ui();
        let again = {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            st.cloud_busy = false;
            if st.cloud.nextcloud.as_ref() == Some(account) {
                st.cloud_error = result
                    .and_then(|()| {
                        if st.cloud.mode != SyncMode::ChooseSource {
                            st.cloud.last_sync = Some(Utc::now().to_rfc3339());
                            st.cloud.save(&st.data_dir)?;
                        }
                        Ok::<(), anyhow::Error>(())
                    })
                    .err()
                    .map(|e| format!("{e:#}"));
            }
            st.show_cloud(&ui);
            std::mem::take(&mut st.cloud_again)
        };
        if again {
            self.cloud_sync();
        }
    }

    fn change_sync_mode(&self, index: i32) {
        let ui = self.ui();
        {
            let mut st = self.st.borrow_mut();
            let Some((mode, _)) = st.sync_options().into_iter().nth(index as usize) else {
                return;
            };
            if st.cloud_busy || mode == st.cloud.mode {
                return st.show_cloud(&ui);
            }
            let old = std::mem::replace(&mut st.cloud.mode, mode);
            let last = st.cloud.last_sync.take();
            if let Err(err) = st.cloud.save(&st.data_dir) {
                st.cloud.mode = old;
                st.cloud.last_sync = last;
                st.show_cloud(&ui);
                return show_error(&ui, err);
            }
            st.cloud_error = None;
            st.show_cloud(&ui);
        }
        self.cloud_sync();
    }

    fn open_nextcloud(&self) {
        let ui = self.ui();
        ui.set_nc_server(s(""));
        ui.set_nc_folder(s("Finance"));
        ui.set_nc_waiting(false);
        ui.set_dialog_error(s(""));
        ui.set_dialog(s("nextcloud"));
    }

    /// Opens Nextcloud's sign-in page in the browser and waits for approval.
    fn nextcloud_sign_in(&self) {
        let ui = self.ui();
        if ui.get_nc_waiting() {
            return;
        }
        let server = match nextcloud::server_url(&ui.get_nc_server()) {
            Ok(url) => url,
            Err(e) => return ui.set_dialog_error(s(format!("{e:#}"))),
        };
        let folder = ui.get_nc_folder().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        self.st.borrow_mut().login_cancel = Some(cancel.clone());
        ui.set_dialog_error(s(""));
        ui.set_nc_waiting(true);
        let app = self.clone();
        let _ = slint::spawn_local(async move {
            let waiting = cancel.clone();
            let result = async move {
                let flow = background(move || {
                    // Before Nextcloud makes an app password that can't be saved.
                    secrets::check()?;
                    nextcloud::start_login(&server)
                })
                .await?;
                if waiting.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                webbrowser::open(&flow.login).context("could not open the browser")?;
                background(move || nextcloud::finish_login(&flow, &folder, &waiting)).await
            }
            .await;
            if cancel.load(Ordering::SeqCst) {
                // Approved after Cancel: don't leave the app password behind.
                if let Ok(Some((account, password))) = result
                    && let Ok(server) = Nextcloud::new(account, password)
                {
                    std::thread::spawn(move || server.revoke());
                }
                return;
            }
            app.st.borrow_mut().login_cancel = None;
            let ui = app.ui();
            ui.set_nc_waiting(false);
            match result {
                Ok(Some((account, password))) => {
                    close_dialog(&ui);
                    app.set_nextcloud(account, password);
                }
                Ok(None) => {}
                Err(e) => ui.set_dialog_error(s(format!("{e:#}"))),
            }
        });
    }

    fn nextcloud_cancel(&self) {
        if let Some(cancel) = self.st.borrow_mut().login_cancel.take() {
            cancel.store(true, Ordering::SeqCst);
        }
        let ui = self.ui();
        ui.set_nc_waiting(false);
        close_dialog(&ui);
    }

    /// Starts syncing through a Nextcloud folder, signed in with an app password for this PC.
    fn set_nextcloud(&self, account: NextcloudAccount, password: String) {
        let ui = self.ui();
        {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let folder = account.folder.clone();
            let server = Nextcloud::new(account.clone(), password.clone());
            let saved = secrets::set(nextcloud::PASSWORD_KEY, &password).and_then(|()| {
                st.cloud.nextcloud = Some(account);
                st.cloud.save(&st.data_dir)
            });
            st.cloud_error = None;
            match saved {
                Ok(()) => show_info(
                    &ui,
                    format!(
                        "Connected to Nextcloud. Categories and rules sync through the {folder} folder."
                    ),
                ),
                Err(e) => {
                    st.cloud.nextcloud = None;
                    // Nothing can use the app password now.
                    let _ = secrets::delete(nextcloud::PASSWORD_KEY);
                    if let Ok(server) = server {
                        std::thread::spawn(move || server.revoke());
                    }
                    show_error(&ui, e.context("could not save the Nextcloud sign-in"));
                }
            }
            st.show_cloud(&ui);
        }
        self.cloud_sync();
    }

    fn open_cloud_folder(&self) {
        let ui = self.ui();
        let Some(account) = &self.st.borrow().cloud.nextcloud else {
            return;
        };
        ui.set_nc_folder(s(&account.folder));
        ui.set_dialog_error(s(""));
        ui.set_dialog(s("cloud-folder"));
    }

    /// Moves sync to another folder in the same account. The merge state stays:
    /// it holds values with their times, which merge with whatever the new
    /// folder has the same way they would in the old one.
    fn set_cloud_folder(&self) {
        let ui = self.ui();
        let folder = nextcloud::folder_path(&ui.get_nc_folder());
        {
            let mut st = self.st.borrow_mut();
            let st = &mut *st;
            let Some(account) = st.cloud.nextcloud.as_mut() else {
                return close_dialog(&ui);
            };
            if account.folder == folder {
                return close_dialog(&ui);
            }
            let old = std::mem::replace(&mut account.folder, folder.clone());
            let last_sync = st.cloud.last_sync.take();
            if let Err(e) = st.cloud.save(&st.data_dir) {
                if let Some(account) = st.cloud.nextcloud.as_mut() {
                    account.folder = old;
                }
                st.cloud.last_sync = last_sync;
                return ui.set_dialog_error(s(format!("could not save the folder: {e:#}")));
            }
            st.peers.clear();
            st.cloud_error = None;
            close_dialog(&ui);
            show_info(
                &ui,
                format!("Categories and rules now sync through the {folder} folder."),
            );
            st.show_cloud(&ui);
        }
        self.cloud_sync();
    }

    fn stop_cloud_sync(&self) {
        self.cloud_timer.stop();
        let ui = self.ui();
        let mut st = self.st.borrow_mut();
        st.stop_cloud_sync();
        st.show_cloud(&ui);
        show_info(&ui, "Stopped syncing with Nextcloud.");
    }
}

impl State {
    fn refresh_all(&mut self, ui: &AppWindow) {
        if let Err(e) = self.try_refresh_all(ui) {
            show_error(ui, e);
        }
    }

    fn try_refresh_all(&mut self, ui: &AppWindow) -> Result<()> {
        // The combos hold list positions, which move when a category is added or renamed.
        let id_at = |index: i32, skip: usize| {
            (index as usize)
                .checked_sub(skip)
                .and_then(|i| self.categories.get(i))
                .map(|c| c.id)
        };
        let rule_category = id_at(ui.get_rule_category(), 0);
        let category_pick = id_at(ui.get_category_pick(), 0);
        let category_filter = id_at(ui.get_category_filter(), 2);
        self.categories = db::categories(&self.conn)?;
        self.icons = cloud_sync::category_icons(&self.conn)?;
        self.category_labels = self
            .categories
            .iter()
            .map(|c| {
                let symbol = self
                    .icons
                    .get(&c.name)
                    .map(String::as_str)
                    .unwrap_or_else(|| crate::icons::default_symbol(&c.name));
                (c.name.clone(), s(crate::icons::label(&c.name, symbol)))
            })
            .collect();
        self.category_labels.insert(
            UNCATEGORIZED.into(),
            // A mark, to line up with the others.
            s(format!("\u{f128}  {UNCATEGORIZED}")),
        );
        self.refresh_dialog(ui)?;
        // Counted again; dropped if a rule or a sync made it pointless.
        if let Some((id, offer)) = self.learn.take()
            && let Some(txn) = db::txn(&self.conn, &id)?
        {
            let offer = edits::rule_offer(&self.conn, &txn, offer.category_id)?;
            self.learn = offer.map(|offer| (id, offer));
        }
        self.show_offer(ui);
        let names = || self.categories.iter().map(|c| c.name.clone());
        ui.set_category_filter_names(strings(
            ["All categories".to_string(), UNCATEGORIZED.to_string()]
                .into_iter()
                .chain(names()),
        ));
        ui.set_rule_category_names(model(
            self.categories
                .iter()
                .map(|c| self.category_label(&c.name))
                .collect(),
        ));
        let index_of = |id: Option<i64>| {
            id.and_then(|id| self.categories.iter().position(|c| c.id == id))
                .map(|i| i as i32)
        };
        ui.set_rule_category(index_of(rule_category).unwrap_or(0));
        ui.set_category_pick(index_of(category_pick).unwrap_or(0));
        if ui.get_category_filter() >= 2 {
            ui.set_category_filter(index_of(category_filter).map_or(0, |i| i + 2));
        }
        self.show_picked_category(ui);
        self.refresh_bar(ui)?;
        self.refresh_dashboard(ui)?;
        self.refresh_accounts(ui)?;
        self.refresh_txns(ui)?;
        self.refresh_rules(ui)?;
        self.data_version = self.read_data_version();
        Ok(())
    }

    /// Changes when another connection writes to the database.
    fn read_data_version(&self) -> i64 {
        self.conn
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .unwrap_or(self.data_version)
    }

    /// Drops everything that points into a database that was replaced or deleted.
    fn forget_database(&mut self, ui: &AppWindow) {
        self.month = first_of_month(self.today);
        self.txn_month = self.month;
        self.learn = None;
        self.pending_import = None;
        self.picker_txn = None;
        self.details = None;
        close_dialog(ui);
        ui.set_import_pending(s(""));
        ui.set_backup_passphrase(s(""));
        ui.set_search(s(""));
        ui.set_account_filter(0);
        ui.set_category_filter(0);
        self.load_settings(ui);
    }

    /// Place of a category in the list.
    fn category_index(&self, id: i64) -> Option<usize> {
        self.categories.iter().position(|c| c.id == id)
    }

    /// For the category chosen under Rules: whether it can be deleted. Another choice, or a
    /// change to the list, needs a new confirmation.
    fn show_picked_category(&self, ui: &AppWindow) {
        let category = self.categories.get(ui.get_category_pick() as usize);
        ui.set_category_custom(category.is_some_and(|c| !db::is_built_in_category(&c.name)));
        ui.set_confirm_delete_category(false);
    }

    /// Brings an open dialog up to date. A sync can replace a pending transaction with the
    /// posted one while its dialog is open; then the dialog closes.
    fn refresh_dialog(&mut self, ui: &AppWindow) -> Result<()> {
        let open = self.picker_txn.as_deref();
        for id in open
            .into_iter()
            .chain(self.details.as_ref().map(|d| d.id.as_str()))
        {
            if db::txn(&self.conn, id)?.is_none() {
                self.close_gone(ui);
                return Ok(());
            }
        }
        self.refresh_details(ui)?;
        let dialog = ui.get_dialog();
        if dialog == "category" || dialog == "icon" {
            let row = |i: i32| ui.get_picker_rows().row_data(usize::try_from(i).ok()?);
            let highlighted = row(ui.get_picker_highlight());
            self.refresh_picker(ui, &dialog);
            // Enter must still pick the row the arrow keys were on.
            if let Some(old) = highlighted
                && let Some(i) = ui
                    .get_picker_rows()
                    .iter()
                    .position(|r| r.label == old.label)
            {
                ui.set_picker_highlight(i as i32);
            }
        }
        Ok(())
    }

    /// Closes the dialogs of a transaction that no longer exists, keeping a note that was
    /// being typed on screen.
    fn close_gone(&mut self, ui: &AppWindow) {
        let note = ui.get_details_note();
        let unsaved =
            (self.details.take()).is_some_and(|details| details.note.trim() != note.trim());
        self.picker_txn = None;
        close_dialog(ui);
        if unsaved {
            show_error(ui, format!("{TXN_GONE} Your note was not saved: {note}"));
        } else {
            show_error(ui, TXN_GONE);
        }
    }

    fn refresh_details(&self, ui: &AppWindow) -> Result<()> {
        let Some(details) = &self.details else {
            return Ok(());
        };
        let t = db::txn(&self.conn, &details.id)?.context(TXN_GONE)?;
        let account = db::account(&self.conn, &t.account_id)?;
        let category = self.categories.iter().find(|c| Some(c.id) == t.category_id);
        ui.set_details(TxnDetails {
            name: s(categorize::display_name(&t)),
            description: s(&t.name),
            amount: s(format_money(t.amount_cents)),
            inflow: t.amount_cents > 0 && !t.is_uncounted_transfer(),
            date: s(t.date.format("%B %-d, %Y").to_string()),
            account: s(account.as_ref().map(account_label).unwrap_or_default()),
            bank: s(account.map(|a| a.institution).unwrap_or_default()),
            status: s(if t.pending { "Pending" } else { "Posted" }),
            transfer: s(if t.is_uncounted_transfer()
                || t.is_transfer && category.is_some_and(|c| c.kind == CategoryKind::Transfer)
            {
                "Matched with an opposite amount in another of your accounts, so it isn't counted as spending or income."
            } else if t.is_transfer {
                "Matched with an opposite amount in another of your accounts, but its category was chosen, so it counts."
            } else {
                ""
            }),
            category: self.category_label(category.map_or(UNCATEGORIZED, |c| &c.name)),
            uncategorized: category.is_none(),
            set_by: s(match t.category_source {
                CategorySource::User => "You",
                CategorySource::Rule => "Your rule",
                CategorySource::Default => "Automatic",
                CategorySource::None => "—",
            }),
        });
        Ok(())
    }

    /// After the category picker: back to the details it was opened from, if any.
    fn leave_picker(&mut self, ui: &AppWindow) {
        self.picker_txn = None;
        if self.details.is_none() {
            return close_dialog(ui);
        }
        match self.refresh_details(ui) {
            Ok(()) => ui.set_dialog(s("txn")),
            Err(e) => {
                self.details = None;
                close_dialog(ui);
                show_error(ui, e);
            }
        }
    }

    /// Shows the rule offer, or drops it if its category is gone.
    fn show_offer(&mut self, ui: &AppWindow) {
        let category = (self.learn.as_ref())
            .and_then(|(_, o)| self.category_index(o.category_id))
            .map(|i| &self.categories[i].name);
        if let (Some((txn, offer)), Some(category)) = (&self.learn, category) {
            // Cut short, so the category always fits.
            ui.set_learn_text(s(format!(
                "Always: \"{}\" → {category}",
                shorten(&offer.pattern, 28)
            )));
            ui.set_learn_count(s(format!(
                "{} {}",
                count(offer.others, "other transaction"),
                if offer.others == 1 {
                    "matches"
                } else {
                    "match"
                }
            )));
            ui.set_details_offer(self.details.as_ref().is_some_and(|d| d.id == *txn));
            ui.set_learn_visible(true);
        } else {
            self.learn = None;
            ui.set_details_offer(false);
            ui.set_learn_visible(false);
        }
    }

    fn category_label(&self, name: &str) -> SharedString {
        self.category_labels
            .get(name)
            .cloned()
            .unwrap_or_else(|| s(name))
    }

    fn refresh_bar(&self, ui: &AppWindow) -> Result<()> {
        let net = db::net_worth(&self.conn)?;
        ui.set_net_label(s(format_money_short(net)));
        ui.set_net_negative(net < 0);
        let items = db::items(&self.conn)?;
        let (label, warn) = if ui.get_busy() {
            ("SYNC …".to_string(), false)
        } else if items.iter().any(|i| i.status != "ok") {
            ("SYNC !".to_string(), true)
        } else {
            match db::meta_get(&self.conn, "last_sync")?.and_then(|t| age_label(&t)) {
                Some((l, mins)) => (format!("SYNC {l}"), mins > 24 * 60 && !items.is_empty()),
                None => ("SYNC".to_string(), false),
            }
        };
        ui.set_sync_label(s(label));
        ui.set_sync_warning(warn);
        Ok(())
    }

    /// Whether there is a later month to look at: up to the current one, and further only
    /// for transactions with a later date.
    fn can_go_past(&self, month: NaiveDate) -> Result<bool> {
        Ok(month < first_of_month(self.today) || db::has_txns_after(&self.conn, month_end(month))?)
    }

    fn refresh_dashboard(&self, ui: &AppWindow) -> Result<()> {
        let (from, to) = (self.month, month_end(self.month));
        ui.set_month_label(s(self.month.format("%B %Y").to_string()));
        ui.set_month_can_next(self.can_go_past(self.month)?);
        let spend = db::spending_by_category(&self.conn, from, to)?;
        let max = spend.first().map_or(1, |c| c.spent_cents.max(1));
        ui.set_spending(updated(
            ui.get_spending(),
            spend
                .iter()
                .map(|c| SpendRow {
                    id: c.category_id.unwrap_or(0) as i32,
                    category: self.category_label(&c.name),
                    amount: s(format_money(c.spent_cents)),
                    fraction: c.spent_cents as f32 / max as f32,
                })
                .collect(),
        ));
        let cf = db::cashflow(&self.conn, from, to)?;
        ui.set_income(s(format_money(cf.income)));
        ui.set_outflow(s(format_money(cf.spending)));
        ui.set_net(s(format_money(cf.income - cf.spending)));
        ui.set_cashflow_negative(cf.income < cf.spending);

        // Per group: a subtotal header, then its accounts.
        let mut accounts = db::accounts(&self.conn)?;
        let any = !accounts.is_empty();
        accounts.retain(|a| !a.hidden);
        ui.set_dash_all_hidden(any && accounts.is_empty());
        let mut rows = Vec::new();
        for group in AccountGroup::ALL {
            let members: Vec<&Account> = accounts
                .iter()
                .filter(|a| AccountGroup::of(a) == group)
                .collect();
            if members.is_empty() {
                continue;
            }
            let total: Cents = members.iter().map(|a| a.balance_cents).sum();
            rows.push(AccountRow {
                is_header: true,
                label: s(group.label()),
                balance: s(format_money(total)),
                negative: total < 0,
                ..Default::default()
            });
            rows.extend(members.iter().map(|a| AccountRow {
                id: s(&a.id),
                label: s(institution_and_account(a)),
                balance: s(format_money(a.balance_cents)),
                negative: a.balance_cents < 0,
                ..Default::default()
            }));
        }
        ui.set_dash_accounts(updated(ui.get_dash_accounts(), rows));
        ui.set_net_worth(s(format_money(db::net_worth(&self.conn)?)));
        let recent = db::list_txns(
            &self.conn,
            &db::TxnFilter {
                limit: Some(10),
                ..Default::default()
            },
        )?;
        ui.set_recent(updated(
            ui.get_recent(),
            recent.iter().map(|r| self.txn_row(r, true)).collect(),
        ));
        Ok(())
    }

    fn refresh_accounts(&mut self, ui: &AppWindow) -> Result<()> {
        let items = db::items(&self.conn)?;
        let accounts = db::accounts(&self.conn)?;
        let mut rows = Vec::new();
        let mut last_group = None;
        for a in &accounts {
            let group = (&a.institution, &a.item_id);
            if last_group != Some(group) {
                let item = items
                    .iter()
                    .find(|i| Some(&i.item_id) == a.item_id.as_ref());
                let (status, detail) = match item {
                    Some(i) => {
                        let detail = match (&i.error, i.status.as_str()) {
                            (Some(e), status) if status != "ok" => e.clone(),
                            _ => i
                                .last_sync
                                .as_deref()
                                .and_then(age_label)
                                .map_or("never synced".to_string(), |(l, _)| {
                                    format!("synced {l} ago")
                                }),
                        };
                        (i.status.clone(), detail)
                    }
                    None => ("file".to_string(), "imported from files".to_string()),
                };
                rows.push(AccountRow {
                    is_header: true,
                    item_id: s(a.item_id.as_deref().unwrap_or_default()),
                    label: s(&a.institution),
                    detail: s(detail),
                    status: s(status),
                    ..Default::default()
                });
                last_group = Some(group);
            }
            rows.push(AccountRow {
                id: s(&a.id),
                label: s(account_label(a)),
                detail: s(&a.kind),
                balance: s(format_money(a.balance_cents)),
                negative: a.balance_cents < 0,
                hidden: a.hidden,
                ..Default::default()
            });
        }
        // Connections whose accounts haven't arrived yet.
        for i in &items {
            if !accounts
                .iter()
                .any(|a| a.item_id.as_deref() == Some(&i.item_id))
            {
                rows.push(AccountRow {
                    is_header: true,
                    item_id: s(&i.item_id),
                    label: s(&i.institution_name),
                    detail: s(i.error.as_deref().unwrap_or("waiting for first sync")),
                    status: s(&i.status),
                    ..Default::default()
                });
            }
        }
        ui.set_account_rows(updated(ui.get_account_rows(), rows));
        self.refresh_net_worth(ui, &accounts)?;
        let filtered = self
            .filter_accounts
            .get(ui.get_account_filter() as usize)
            .cloned()
            .flatten();
        // A hidden account's transactions aren't listed, so it would always look empty.
        let visible = || accounts.iter().filter(|a| !a.hidden);
        self.filter_accounts = std::iter::once(None)
            .chain(visible().map(|a| Some(a.id.clone())))
            .collect();
        ui.set_account_names(strings(
            std::iter::once("All accounts".to_string())
                .chain(visible().map(institution_and_account)),
        ));
        let index = filtered
            .and_then(|id| {
                self.filter_accounts
                    .iter()
                    .position(|a| a.as_ref() == Some(&id))
            })
            .unwrap_or(0);
        ui.set_account_filter(index as i32);
        Ok(())
    }

    /// The chart reads every transaction, so it is filled only while its panel is open;
    /// opening the panel refreshes it.
    fn refresh_net_worth(&self, ui: &AppWindow, accounts: &[Account]) -> Result<()> {
        if ui.get_panel() != "accts" {
            return Ok(());
        }
        let range = ChartRange::ALL
            .get(ui.get_net_range() as usize)
            .copied()
            .unwrap_or(ChartRange::YearToDate);
        let series = reports::net_worth_series(
            accounts,
            &db::all_txns(&self.conn)?,
            &db::balance_history(&self.conn)?,
            range.start(self.today),
            self.today,
        );
        let shape = reports::chart_shape(&series);
        let (first, now) = (series[0].cents, series[series.len() - 1].cents);
        // The points first: the chart looks them up as soon as it has a line.
        ui.set_net_points(model(
            series
                .iter()
                .zip(&shape.heights)
                .map(|(p, height)| ChartPoint {
                    date: s(p.date.format("%b %-d, %Y").to_string()),
                    value: s(format_money(p.cents)),
                    height: *height,
                })
                .collect(),
        ));
        ui.set_net_worth_chart(NetWorth {
            value: s(format_money(now)),
            change: s(if series.len() < 2 {
                String::new()
            } else {
                reports::change_label(first, now).unwrap_or("No change".into())
            }),
            down: now < first,
            line: s(shape.line),
            area: s(shape.area),
        });
        Ok(())
    }

    fn refresh_txns(&self, ui: &AppWindow) -> Result<()> {
        let search = ui.get_search().to_string();
        // A search covers all dates.
        let all_time = !search.trim().is_empty();
        let category_id = match ui.get_category_filter() {
            0 => None,
            1 => Some(None),
            n => self.categories.get(n as usize - 2).map(|c| Some(c.id)),
        };
        let filter = db::TxnFilter {
            from: (!all_time).then_some(self.txn_month),
            to: (!all_time).then(|| month_end(self.txn_month)),
            account_id: self
                .filter_accounts
                .get(ui.get_account_filter() as usize)
                .cloned()
                .flatten(),
            category_id,
            search: all_time.then_some(search),
            limit: None,
        };
        let rows = db::list_txns(&self.conn, &filter)?;
        let kinds = self.categories.iter().map(|c| (c.id, c.kind)).collect();
        let sum = reports::totals(rows.iter().map(|r| &r.txn), &kinds);
        let uncategorized = rows.iter().filter(|r| r.txn.category_id.is_none()).count();
        ui.set_txn_month_label(s(if all_time {
            "All dates".to_string()
        } else {
            self.txn_month.format("%B %Y").to_string()
        }));
        ui.set_txn_all_dates(all_time);
        ui.set_txn_month_can_next(self.can_go_past(self.txn_month)?);
        ui.set_txn_footer(s(format!(
            "{} · income {} · spending {} · {uncategorized} uncategorized · transfers excluded from totals",
            count(rows.len(), "transaction"),
            format_money(sum.income),
            format_money(sum.spending),
        )));
        let rows = rows.iter().map(|r| self.txn_row(r, false)).collect();
        update_rows(&self.txn_model, rows);
        Ok(())
    }

    fn refresh_rules(&self, ui: &AppWindow) -> Result<()> {
        let names: HashMap<i64, &str> = self
            .categories
            .iter()
            .map(|c| (c.id, c.name.as_str()))
            .collect();
        let accounts = db::accounts(&self.conn)?;
        // A new rule can take a deleted one's id, so it needs its own confirmation.
        ui.set_confirm_rule(-1);
        let rows = db::rules(&self.conn)?
            .iter()
            .map(|r| {
                let mut d = format!("{} \"{}\"", r.match_type.as_str(), r.pattern);
                if r.field != RuleField::Any {
                    d = format!("{} {d}", r.field.as_str());
                }
                if let Some(id) = &r.account_id {
                    let account = accounts.iter().find(|a| a.id == *id);
                    let name = account.map_or(id.clone(), institution_and_account);
                    d += &format!(" in {name}");
                }
                if let Some(min) = r.min_cents {
                    d += &format!(" from {}", format_money(min));
                }
                if let Some(max) = r.max_cents {
                    d += &format!(" up to {}", format_money(max));
                }
                RuleRow {
                    id: r.id as i32,
                    description: s(d),
                    category: self
                        .category_label(names.get(&r.category_id).copied().unwrap_or_default()),
                }
            })
            .collect();
        ui.set_rules(updated(ui.get_rules(), rows));
        Ok(())
    }

    fn load_settings(&self, ui: &AppWindow) {
        ui.set_data_dir(s(self.data_dir.display().to_string()));
        self.show_interval(ui);
        match secrets::get(secrets::SIMPLEFIN_ACCESS_URL) {
            Ok(v) => ui.set_sfin_connected(v.is_some()),
            Err(e) => show_error(ui, e),
        }
        self.show_cloud(ui);
    }

    fn show_interval(&self, ui: &AppWindow) {
        let hours: Option<i64> = db::meta_get(&self.conn, META_INTERVAL)
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok());
        let index = INTERVAL_HOURS
            .iter()
            .position(|h| Some(*h) == hours)
            .unwrap_or(DEFAULT_INTERVAL);
        ui.set_interval_index(index as i32);
    }

    /// Fills the picker with `rows`. Enter picks the first match of a search.
    fn show_picker_rows(&self, ui: &AppWindow, rows: Vec<PickRow>) {
        let place = |i: Option<usize>| i.map_or(-1, |i| i as i32);
        let searching = !ui.get_picker_query().trim().is_empty();
        ui.set_picker_current(place(rows.iter().position(|r| r.selected)));
        ui.set_picker_highlight(place(
            rows.iter().position(|r| !r.header).filter(|_| searching),
        ));
        ui.set_picker_rows(model(rows));
    }

    /// Rows of the category or icon picker for the search text. Categories are Automatic,
    /// then the matches by kind.
    fn refresh_picker(&self, ui: &AppWindow, dialog: &str) {
        let query = ui.get_picker_query().trim().to_lowercase();
        if dialog == "icon" {
            let current = self.icons.get(&self.icon_category).map(String::as_str);
            let mut rows = Vec::new();
            if query.is_empty() {
                rows.push(PickRow {
                    label: s("Use default icon"),
                    selected: current.is_none(),
                    ..Default::default()
                });
            }
            rows.extend(
                crate::icons::ICONS
                    .iter()
                    .enumerate()
                    .filter(|(_, (symbol, _, words))| {
                        symbol.contains(query.as_str()) || words.contains(query.as_str())
                    })
                    .map(|(i, &(symbol, glyph, _))| PickRow {
                        index: i as i32 + 1,
                        label: s(format!(
                            "{glyph}  {}",
                            symbol.trim_end_matches(".fill").replace('.', " ")
                        )),
                        selected: current == Some(symbol),
                        header: false,
                    }),
            );
            ui.set_picker_can_create(false);
            return self.show_picker_rows(ui, rows);
        }
        let current = self
            .picker_txn
            .as_deref()
            .and_then(|id| db::txn(&self.conn, id).ok().flatten())
            .and_then(|t| t.category_id);
        let mut rows = Vec::new();
        if query.is_empty() {
            rows.push(PickRow {
                index: 0,
                label: s("\u{f013}  Automatic"),
                header: false,
                selected: false,
            });
        }
        let sections = [
            (CategoryKind::Expense, "Spending"),
            (CategoryKind::Income, "Income"),
            (CategoryKind::Transfer, "Transfers"),
        ];
        for (kind, title) in sections {
            let matches: Vec<PickRow> = (self.categories.iter().enumerate())
                .filter(|(_, c)| c.kind == kind && c.name.to_lowercase().contains(&query))
                .map(|(i, c)| PickRow {
                    index: i as i32 + 1,
                    label: self.category_label(&c.name),
                    header: false,
                    selected: current == Some(c.id),
                })
                .collect();
            if !matches.is_empty() {
                rows.push(PickRow {
                    label: s(title),
                    header: true,
                    ..Default::default()
                });
                rows.extend(matches);
            }
        }
        let exists = self
            .categories
            .iter()
            .any(|c| c.name.to_lowercase() == query);
        ui.set_picker_can_create(!query.is_empty() && !exists);
        self.show_picker_rows(ui, rows);
    }

    fn sync_options(&self) -> Vec<(SyncMode, String)> {
        let mut options = vec![
            (SyncMode::TwoWay, "Two-way · all devices".into()),
            (SyncMode::DownloadAll, "Download only · all devices".into()),
            (
                SyncMode::ChooseSource,
                "Download only · choose a device…".into(),
            ),
        ];
        let mut peers = self.peers.clone();
        if let SyncMode::DownloadFrom(id) = &self.cloud.mode {
            peers.entry(id.clone()).or_insert_with(|| "Device".into());
        }
        options.extend(peers.into_iter().map(|(id, platform)| {
            let label = format!(
                "Download from {platform} · {}",
                id.split('-').next().unwrap_or(&id)
            );
            (SyncMode::DownloadFrom(id), label)
        }));
        options
    }

    fn show_cloud(&self, ui: &AppWindow) {
        let options = self.sync_options();
        let index = options
            .iter()
            .position(|(mode, _)| mode == &self.cloud.mode)
            .unwrap_or(0);
        ui.set_sync_modes(strings(options.into_iter().map(|(_, label)| label)));
        ui.set_sync_mode_index(index as i32);
        ui.set_this_device(s(format!(
            "Linux · {}",
            self.cloud
                .device
                .split('-')
                .next()
                .unwrap_or(&self.cloud.device)
        )));
        let Some(account) = &self.cloud.nextcloud else {
            ui.set_cloud_on(false);
            ui.set_cloud_syncing(false);
            return;
        };
        let status = if self.cloud_busy {
            "Syncing…".to_string()
        } else if let Some(e) = &self.cloud_error {
            e.clone()
        } else if self.cloud.mode == SyncMode::ChooseSource {
            if self.peers.is_empty() {
                "No other devices found".into()
            } else {
                "Choose a device in Sync mode".into()
            }
        } else {
            match self.cloud.last_sync.as_deref().and_then(age_label) {
                Some((l, _)) if l == "now" => "Synced just now".to_string(),
                Some((l, _)) => format!("Synced {l} ago"),
                None => "Not synced yet".to_string(),
            }
        };
        ui.set_cloud_on(true);
        ui.set_cloud_account(s(format!("{} on {}", account.login_name, account.host())));
        ui.set_cloud_status(s(format!("Folder {} · {status}", account.folder)));
        ui.set_cloud_error(self.cloud_error.is_some() && !self.cloud_busy);
        ui.set_cloud_syncing(self.cloud_busy);
    }

    /// Signs this PC out of Nextcloud, deleting its app password there and
    /// here. Joining again later takes the times of its choices from the shared files.
    fn stop_cloud_sync(&mut self) {
        if let Some(account) = self.cloud.nextcloud.take() {
            if let Ok(server) = nextcloud_client(account) {
                std::thread::spawn(move || server.revoke());
            }
            let _ = secrets::delete(nextcloud::PASSWORD_KEY);
        }
        self.peers.clear();
        self.cloud = cloud_sync::Config::for_device(self.cloud.device.clone());
        if self.cloud.save(&self.data_dir).is_err() {
            // Without the file, sync is off too.
            let _ = std::fs::remove_file(cloud_sync::Config::path(&self.data_dir));
        }
        self.cloud_error = None;
        self.cloud_again = false;
    }

    /// Sets a category by hand and offers it as a rule. `index` 0 is Automatic: clears the
    /// choice, so the rules decide again.
    fn set_category(&mut self, ui: &AppWindow, txn_id: &str, index: i32) -> Result<()> {
        let txn = db::txn(&self.conn, txn_id)?.context(TXN_GONE)?;
        self.learn = None;
        if index == 0 {
            edits::clear_category(&self.conn, txn_id)?;
        } else {
            let category = self
                .categories
                .get(index as usize - 1)
                .context("category not found")?;
            let id = category.id;
            db::set_txn_category(&self.conn, txn_id, Some(id), CategorySource::User)?;
            self.learn = edits::rule_offer(&self.conn, &txn, id)?.map(|o| (txn.id, o));
        }
        self.show_offer(ui);
        self.refresh_txns(ui)?;
        self.refresh_dashboard(ui)
    }

    fn txn_row(&self, r: &db::TxnListRow, short_date: bool) -> TxnRow {
        let t = &r.txn;
        TxnRow {
            id: s(&t.id),
            date: s(t
                .date
                .format(if short_date { "%m/%d" } else { "%m/%d/%y" })
                .to_string()),
            name: s(categorize::display_name(t)),
            account: s(&r.account_label),
            category: self.category_label(r.category_name.as_deref().unwrap_or(UNCATEGORIZED)),
            uncategorized: t.category_id.is_none(),
            amount: s(format_money(t.amount_cents)),
            inflow: t.amount_cents > 0,
            pending: t.pending,
            transfer: t.is_uncounted_transfer(),
            note: t.notes.is_some(),
        }
    }
}

fn nextcloud_client(account: NextcloudAccount) -> Result<Nextcloud> {
    let password = secrets::get(nextcloud::PASSWORD_KEY)?.context(nextcloud::SIGNED_OUT)?;
    Nextcloud::new(account, password)
}

async fn background<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (sender, receiver) = futures_channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(work());
    });
    receiver
        .await
        .context("the background task stopped unexpectedly")?
}

fn sync_due(conn: &Connection, interval_index: i32) -> bool {
    let hours = INTERVAL_HOURS
        .get(interval_index as usize)
        .copied()
        .unwrap_or(0);
    if hours == 0 || db::items(conn).map_or(true, |i| i.is_empty()) {
        return false;
    }
    match db::meta_get(conn, "last_sync")
        .ok()
        .flatten()
        .and_then(|t| age_label(&t))
    {
        Some((_, mins)) => mins >= hours * 60,
        None => true,
    }
}

fn first_of_month(d: NaiveDate) -> NaiveDate {
    d.with_day(1).unwrap()
}

fn add_months(d: NaiveDate, n: i32) -> NaiveDate {
    let total = d.year() * 12 + d.month0() as i32 + n;
    NaiveDate::from_ymd_opt(total.div_euclid(12), total.rem_euclid(12) as u32 + 1, 1).unwrap()
}

/// `month` moved by `n`; 0 is the current month.
fn shifted(month: NaiveDate, n: i32) -> NaiveDate {
    if n == 0 {
        first_of_month(Local::now().date_naive())
    } else {
        add_months(month, n)
    }
}

fn month_end(d: NaiveDate) -> NaiveDate {
    add_months(d, 1) - Duration::days(1)
}

/// Age of an RFC 3339 timestamp: ("5m", 5), ("3h", 180), ("2d", 2880).
fn age_label(ts: &str) -> Option<(String, i64)> {
    let t = DateTime::parse_from_rfc3339(ts).ok()?.with_timezone(&Utc);
    let mins = (Utc::now() - t).num_minutes().max(0);
    let label = match mins {
        0 => "now".to_string(),
        m if m < 60 => format!("{m}m"),
        m if m < 60 * 24 => format!("{}h", m / 60),
        m => format!("{}d", m / (60 * 24)),
    };
    Some((label, mins))
}

fn s(v: impl AsRef<str>) -> SharedString {
    SharedString::from(v.as_ref())
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

/// `current` with these rows, or a new model if it has no list yet.
fn updated<T: Clone + PartialEq + 'static>(current: ModelRc<T>, rows: Vec<T>) -> ModelRc<T> {
    match current.as_any().downcast_ref::<VecModel<T>>() {
        Some(list) => update_rows(list, rows),
        None => return model(rows),
    }
    current
}

/// Changes only the rows that differ. Replacing all of them would rebuild the row whose
/// button has the keyboard focus, and without a focus no shortcut works.
fn update_rows<T: Clone + PartialEq + 'static>(list: &VecModel<T>, mut rows: Vec<T>) {
    let shared = list.row_count().min(rows.len());
    let added = rows.split_off(shared);
    for (i, row) in rows.into_iter().enumerate() {
        if list.row_data(i).as_ref() != Some(&row) {
            list.set_row_data(i, row);
        }
    }
    while list.row_count() > shared {
        list.remove(list.row_count() - 1);
    }
    list.extend(added);
}

fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    model(v.into_iter().map(SharedString::from).collect())
}

fn account_label(a: &Account) -> String {
    match &a.mask {
        Some(m) if !m.is_empty() => format!("{} •{m}", a.name),
        _ => a.name.clone(),
    }
}

/// "Amex Blue Cash •1005"; no repeated bank ("Discover it Card •3321").
fn institution_and_account(a: &Account) -> String {
    let inst = short_institution(&a.institution);
    let label = account_label(a);
    if label.to_lowercase().starts_with(&inst.to_lowercase()) {
        label
    } else {
        format!("{inst} {label}")
    }
}

fn one_line(text: &str) -> String {
    text.lines().map(str::trim).collect::<Vec<_>>().join(" ")
}

fn shorten(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_string();
    }
    let start: String = text.chars().take(chars - 1).collect();
    format!("{}…", start.trim_end())
}

fn delete_warning(name: &str, txns: i64, rules: i64) -> String {
    if txns == 0 && rules == 0 {
        return format!("Delete \"{name}\"? No transactions or rules use it.");
    }
    let mut parts = Vec::new();
    if rules > 0 {
        parts.push(format!("deletes {}", count(rules, "rule")));
    }
    if txns > 0 {
        parts.push(format!("categorizes {} again", count(txns, "transaction")));
    }
    format!("Deleting \"{name}\" also {}.", parts.join(" and "))
}

/// The next row up or down that can be picked, past headers. Stays put at the ends.
fn step_row(headers: &[bool], from: Option<usize>, by: i32) -> Option<usize> {
    let rows = 0..headers.len();
    let pickable = |i: &usize| !headers[*i];
    match from {
        None => rows.clone().find(pickable),
        Some(i) if by > 0 => rows.skip(i + 1).find(pickable).or(from),
        Some(i) => rows.take(i).rev().find(pickable).or(from),
    }
}

thread_local! {
    /// Clears a message that needs no answer.
    static MESSAGE_TIMER: slint::Timer = slint::Timer::default();
}

/// Stays until it is dismissed or replaced.
fn show_error(ui: &AppWindow, e: impl Display) {
    show_message(ui, &format!("{e:#}"), true);
}

/// Goes away by itself, later for a longer text.
fn show_info(ui: &AppWindow, msg: impl AsRef<str>) {
    let msg = msg.as_ref();
    show_message(ui, msg, false);
    let time = std::time::Duration::from_millis(4000 + 40 * msg.chars().count() as u64);
    let ui = ui.as_weak();
    MESSAGE_TIMER.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, time, move || {
            if let Some(ui) = ui.upgrade() {
                ui.set_message(s(""));
            }
        });
    });
}

/// Stays while the work runs; its result replaces it.
fn show_progress(ui: &AppWindow, msg: impl AsRef<str>) {
    show_message(ui, msg.as_ref(), false);
}

fn show_message(ui: &AppWindow, msg: &str, error: bool) {
    MESSAGE_TIMER.with(slint::Timer::stop);
    ui.set_message_error(error);
    ui.set_message(s(msg));
}

fn close_dialog(ui: &AppWindow) {
    ui.set_dialog(s(""));
    ui.set_dialog_error(s(""));
}

fn report(ui: &AppWindow, result: Result<impl AsRef<str>>) {
    match result {
        Ok(msg) => show_info(ui, msg),
        Err(e) => show_error(ui, e),
    }
}

fn reveal_in_file_manager(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    Command::new("xdg-open")
        .arg(dir)
        .spawn()
        .with_context(|| format!("opening {} in the file manager", dir.display()))?;
    Ok(())
}

fn export_csv(conn: &Connection, path: &Path) -> Result<usize> {
    let rows = db::list_txns(conn, &db::TxnFilter::default())?;
    let mut w = csv::Writer::from_path(path)?;
    w.write_record([
        "date",
        "account",
        "description",
        "merchant",
        "category",
        "amount",
        "pending",
        "transfer",
        "notes",
    ])?;
    for r in &rows {
        let t = &r.txn;
        w.write_record([
            t.date.to_string(),
            r.account_label.clone(),
            t.name.clone(),
            t.merchant_name.clone().unwrap_or_default(),
            r.category_name.clone().unwrap_or_default(),
            format!("{:.2}", t.amount_cents as f64 / 100.0),
            t.pending.to_string(),
            t.is_transfer.to_string(),
            t.notes.clone().unwrap_or_default(),
        ])?;
    }
    w.flush()?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrow_keys_skip_headers_and_stop_at_the_ends() {
        // Automatic, "Spending", two categories, "Income", one category.
        let headers = [false, true, false, false, true, false];
        assert_eq!(step_row(&headers, None, 1), Some(0));
        assert_eq!(step_row(&headers, None, -1), Some(0));
        assert_eq!(step_row(&headers, Some(0), 1), Some(2));
        assert_eq!(step_row(&headers, Some(3), 1), Some(5));
        assert_eq!(step_row(&headers, Some(5), 1), Some(5));
        assert_eq!(step_row(&headers, Some(5), -1), Some(3));
        assert_eq!(step_row(&headers, Some(2), -1), Some(0));
        assert_eq!(step_row(&headers, Some(0), -1), Some(0));
        // A search with matches starts under a header.
        assert_eq!(step_row(&[true, false], Some(1), -1), Some(1));
        assert_eq!(step_row(&[], None, 1), None);
        assert_eq!(step_row(&[true], None, 1), None);
    }

    #[test]
    fn counts_and_delete_warnings_read_right() {
        assert_eq!(count(1, "rule"), "1 rule");
        assert_eq!(count(0usize, "rule"), "0 rules");
        assert_eq!(
            delete_warning("Coffee", 28, 1),
            "Deleting \"Coffee\" also deletes 1 rule and categorizes 28 transactions again."
        );
        assert_eq!(
            delete_warning("Coffee", 1, 0),
            "Deleting \"Coffee\" also categorizes 1 transaction again."
        );
        assert_eq!(
            delete_warning("Coffee", 0, 0),
            "Delete \"Coffee\"? No transactions or rules use it."
        );
    }

    #[test]
    fn a_refresh_changes_only_the_rows_that_differ() {
        for (old, new) in [
            (vec![1, 2, 3], vec![1, 5, 3]),
            (vec![1, 2, 3], vec![4]),
            (vec![1], vec![1, 2, 3]),
            (vec![], vec![1]),
            (vec![1, 2], vec![]),
        ] {
            let current = model(old);
            let after = updated(current.clone(), new.clone());
            assert_eq!(after.iter().collect::<Vec<_>>(), new);
            assert!(after == current);
        }
        // A property nothing was set to has no list.
        let first = updated(ModelRc::default(), vec![1, 2]);
        assert_eq!(first.iter().collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn long_patterns_are_cut() {
        assert_eq!(shorten("CAFÉ", 4), "CAFÉ");
        assert_eq!(shorten("CAFÉ ZORBLAX", 7), "CAFÉ Z…");
        assert_eq!(shorten("CAFÉ ZORBLAX", 6), "CAFÉ…");
    }

    #[test]
    fn notes_show_on_one_line() {
        assert_eq!(one_line("for Dad\r\n keep it\n"), "for Dad keep it");
        assert_eq!(one_line(""), "");
    }

    #[test]
    fn months_shift_and_return() {
        let d = |s: &str| s.parse::<NaiveDate>().unwrap();
        assert_eq!(shifted(d("2026-01-01"), -1), d("2025-12-01"));
        assert_eq!(shifted(d("2026-12-01"), 1), d("2027-01-01"));
        assert_eq!(
            shifted(d("2001-01-01"), 0),
            first_of_month(Local::now().date_naive())
        );
        assert_eq!(month_end(d("2028-02-01")), d("2028-02-29"));
    }
}
