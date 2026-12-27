//! The window, the tray icon, the toasts and the taskbar number: everything that needs Tauri.
//! The rules are pure functions at the end of the file; the commands only hand on to [`Host`],
//! which knows nothing of Tauri.
//!
//! Traps: `setup` runs outside the runtime, so what spawns goes through `async_runtime`, and an
//! error it gives is a panic; a page that reloads does not end the loop that feeds it, so
//! [`Feeds`] keeps one of each; creating a window in a synchronous command or in the
//! single-instance callback deadlocks on Windows; a second launch hands over the working
//! directory it has when [`run`] is called, so nobody may change it before.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use tauri::{
    AppHandle, Emitter, Manager, RunEvent, State, Theme, Url, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
    async_runtime::{self, JoinHandle},
    image::Image,
    ipc::Channel,
    menu::{MenuBuilder, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    webview::{Color, NewWindowResponse},
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_window_state::StateFlags;
use tokio::sync::{Notify, oneshot, watch::Sender};

use crate::{
    clock::now_unix,
    host::{Host, answering, something_runs},
    launch::{self, Open},
    model::{
        Act, ActError, Activity, AppState, Fix, Project, Subject, TranscriptPage, Turn, TurnKind,
    },
    project::{CLOSE_WITHIN, rejected},
    transcript,
};

const WINDOW: &str = "main";
/// How often a followed transcript is read again.
const FOLLOW_EVERY: Duration = Duration::from_millis(400);
/// A page that has not asked for its state by then is shown as it is, so that a broken one is
/// seen and not taken for an app that does not start.
const SHOW_AFTER: Duration = Duration::from_secs(4);
/// The page listens for [`select`] a moment after it asked for its state.
const LISTENS_AFTER: Duration = Duration::from_millis(100);
/// How often it is looked whether the window is in front, besides when it says so itself.
const FRONT_EVERY: Duration = Duration::from_secs(5);
/// Windows changes from one window to the other in that time.
const FRONT_AFTER: Duration = Duration::from_millis(100);
/// The app ends that long after the owner quit it, whatever still hangs: [`Host::close`] waits
/// at most twice [`CLOSE_WITHIN`].
pub const END_WITHIN: Duration = CLOSE_WITHIN.saturating_mul(2).saturating_add(EXIT_WITHIN);
/// The window's thread ends the app in that time, or it hangs.
const EXIT_WITHIN: Duration = Duration::from_secs(5);

/// How the app was started.
pub struct Start {
    pub open: Open,
    /// The data folder. The webview's files and the window's place go there.
    pub data: PathBuf,
    /// Tells apart apps that may run side by side: the released one, a debug build, a trial with
    /// a data folder of its own. The second launch of one hands its folder to the first.
    pub instance: Option<String>,
}

/// Runs the app until the owner quits it, and gives its exit code. `host` is called once this is
/// the only instance.
pub fn run(
    start: Start,
    host: impl FnOnce() -> anyhow::Result<Host> + Send + 'static,
) -> anyhow::Result<i32> {
    let mut context = tauri::generate_context!();
    if let Some(instance) = &start.instance {
        let identifier = &mut context.config_mut().identifier;
        *identifier = format!("{identifier}.{instance}");
    }
    let app = tauri::Builder::default()
        // First, so that a second launch ends before anything else happens in it.
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            let what = launch::handed(&args, Path::new(&cwd));
            // Windows starts it at sign-in, and it runs already.
            if what == Open::Tray {
                return;
            }
            let app = app.clone();
            async_runtime::spawn(async move {
                // It comes that early when the icon is clicked twice.
                let begun = &app.state::<Begun>().0;
                let _ = begun.subscribe().wait_for(|begun| *begun).await;
                show(&app);
                open(&app, what).await;
            });
        }))
        .manage(Begun(Sender::new(false)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_window_state::Builder::new()
                // Without VISIBLE: a window that was in the tray at the end would stay hidden.
                .with_state_flags(StateFlags::SIZE | StateFlags::POSITION | StateFlags::MAXIMIZED)
                // Absolute, so it lands there and not in the plugin's own folder.
                .with_filename(start.data.join("window.json").to_string_lossy())
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            watch,
            open_folder,
            close_project,
            act,
            set_at_once,
            set_notifications,
            pause_all,
            resume_all,
            quit,
            follow,
            unfollow,
            open_link,
        ])
        .setup(move |app| {
            let app = app.handle();
            if let Err(error) = host()
                .and_then(|host| begin(app, host, start).context("There is no window for the page"))
            {
                tracing::error!("cannot start: {error:#}");
                fail(app, &format!("{error:#}"));
            }
            Ok(())
        })
        .build(context)
        .context("There is no window to show")?;
    Ok(app.run_return(|app, event| {
        if let RunEvent::WindowEvent { event, .. } = event {
            window_event(app, &event);
        }
    }))
}

fn begin(app: &AppHandle, host: Host, start: Start) -> tauri::Result<()> {
    app.manage(host.clone());
    app.manage(Feeds::default());
    app.manage(Shown(AtomicBool::new(start.open == Open::Tray)));
    app.manage(Listens(Sender::new(false)));
    app.manage(Focus(Notify::new()));
    app.manage(Asks(AtomicBool::new(false)));
    build_window(app, start.data.join("webview"))?;
    build_tray(app)?;
    watch_turns(app.clone(), &host);
    async_runtime::spawn(watch_front(app.clone(), host));
    let shown = app.clone();
    async_runtime::spawn(async move {
        tokio::time::sleep(SHOW_AFTER).await;
        first_show(&shown);
    });
    let app = app.clone();
    app.state::<Begun>().0.send_replace(true);
    async_runtime::spawn(async move { open(&app, start.open).await });
    Ok(())
}

/// Turns on once the window and all that serves it are there.
struct Begun(Sender<bool>);

/// Set once the window was shown, or when it is meant to stay in the tray.
struct Shown(AtomicBool);

/// Whether the page hears what is emitted to it.
struct Listens(Sender<bool>);

/// The window may have come to the front or left it.
struct Focus(Notify);

/// The window as Windows knows it, to look for it without asking its thread.
struct Handle(isize);

/// The owner is being asked whether to quit.
struct Asks(AtomicBool);

/// The loops that feed the page, so that a reloaded one ends those of the page before it.
#[derive(Default)]
struct Feeds {
    state: Mutex<Option<JoinHandle<()>>>,
    transcript: Mutex<Option<JoinHandle<()>>>,
}

fn replace(slot: &Mutex<Option<JoinHandle<()>>>, next: Option<JoinHandle<()>>) {
    let before = std::mem::replace(&mut *slot.lock().expect("feed lock poisoned"), next);
    if let Some(before) = before {
        before.abort();
    }
}

// The commands of `web/src/lib/core.ts`.

#[tauri::command]
fn watch(
    app: AppHandle,
    host: State<'_, Host>,
    feeds: State<'_, Feeds>,
    channel: Channel<AppState>,
) {
    let mut states = host.states();
    let feed = async_runtime::spawn(async move {
        loop {
            if channel.send(states.now()).is_err() {
                return;
            }
            // The page has something to draw now, so the window does not flash white.
            first_show(&app);
            let listens = &app.state::<Listens>().0;
            if !*listens.borrow() {
                tokio::time::sleep(LISTENS_AFTER).await;
                listens.send_replace(true);
            }
            if !states.changed().await {
                return;
            }
        }
    });
    replace(&feeds.state, Some(feed));
    // A page asks for this first, so the transcript is one of the page before it.
    replace(&feeds.transcript, None);
}

/// Opens a project and answers with its id; without a path the owner picks the folder, and
/// `None` means they did not.
#[tauri::command]
async fn open_folder(
    app: AppHandle,
    host: State<'_, Host>,
    path: Option<String>,
) -> Result<Option<String>, ActError> {
    let folder = match path {
        Some(path) => Some(PathBuf::from(path)),
        None => pick_folder(&app).await,
    };
    match folder {
        Some(folder) => host.open_folder(folder).await.map(Some),
        None => Ok(None),
    }
}

#[tauri::command]
async fn close_project(host: State<'_, Host>, id: String) -> Result<(), ActError> {
    host.close_project(&id).await
}

#[tauri::command]
async fn act(
    app: AppHandle,
    host: State<'_, Host>,
    project: String,
    act: Act,
) -> Result<(), ActError> {
    if let Act::Fix {
        fix: Fix::ChooseFolder,
    } = act
    {
        if let Some(folder) = pick_folder(&app).await {
            host.move_project(&project, folder).await?;
        }
        return Ok(());
    }
    host.act(&project, act).await
}

#[tauri::command]
async fn set_at_once(host: State<'_, Host>, n: u32) -> Result<(), ActError> {
    host.set_at_once(n).await
}

#[tauri::command]
async fn set_notifications(host: State<'_, Host>, on: bool) -> Result<(), ActError> {
    host.set_notifications(on).await
}

#[tauri::command]
async fn pause_all(host: State<'_, Host>) -> Result<(), ActError> {
    host.pause_all().await
}

#[tauri::command]
async fn resume_all(host: State<'_, Host>) -> Result<(), ActError> {
    host.resume_all().await
}

#[tauri::command]
fn quit(app: AppHandle) {
    ask_to_quit(&app);
}

/// Sends a session's transcript from its start, and then what is added to it.
#[tauri::command]
fn follow(
    host: State<'_, Host>,
    feeds: State<'_, Feeds>,
    project: String,
    issue: u64,
    file: String,
    channel: Channel<TranscriptPage>,
) -> Result<(), ActError> {
    let path = host.transcript(&project, issue, &file)?;
    let feed = async_runtime::spawn(async move {
        let mut after = 0;
        let mut first = true;
        loop {
            // No file yet: the session is about to start. The page waits for the first answer
            // before it draws the session, so an empty one goes out too.
            let page = transcript::read_page(&path, after)
                .await
                .unwrap_or(TranscriptPage {
                    entries: Vec::new(),
                    next: after,
                    truncated: false,
                });
            after = page.next;
            if (first || !page.entries.is_empty()) && channel.send(page).is_err() {
                return;
            }
            first = false;
            tokio::time::sleep(FOLLOW_EVERY).await;
        }
    });
    replace(&feeds.transcript, Some(feed));
    Ok(())
}

#[tauri::command]
fn unfollow(feeds: State<'_, Feeds>) {
    replace(&feeds.transcript, None);
}

#[tauri::command]
fn open_link(url: String) -> Result<(), ActError> {
    let Some(url) = link(&url) else {
        return Err(rejected(
            "afterhours opens only links to GitHub and Claude.",
        ));
    };
    browse(&url).map_err(|error| rejected(format!("Windows could not open the link: {error}")))
}

// Window and tray.

fn build_window(app: &AppHandle, webview: PathBuf) -> tauri::Result<()> {
    let window = WebviewWindowBuilder::new(app, WINDOW, WebviewUrl::default())
        .title("afterhours")
        .inner_size(1240.0, 800.0)
        .min_inner_size(560.0, 420.0)
        .visible(false)
        // A page takes the focus also in a hidden window, and tells of it.
        .focused(false)
        .data_directory(webview)
        .on_navigation(is_the_page)
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()?;
    app.manage(Handle(window.hwnd()?.0 as isize));
    let dark = window.theme().is_ok_and(|theme| theme == Theme::Dark);
    // `--desk` of the page, so that nothing flashes before it is drawn.
    let desk = if dark {
        Color(0x12, 0x14, 0x1a, 255)
    } else {
        Color(0xec, 0xee, 0xf3, 255)
    };
    window.set_background_color(Some(desk))
}

fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(WINDOW)
}

/// Shows the window the first time, unless the app was started into the tray.
fn first_show(app: &AppHandle) {
    if let Some(shown) = app.try_state::<Shown>()
        && !shown.0.swap(true, Ordering::Relaxed)
    {
        show(app);
    }
}

fn show(app: &AppHandle) {
    if let Some(shown) = app.try_state::<Shown>() {
        shown.0.store(true, Ordering::Relaxed);
    }
    if let Some(window) = window(app) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        // A hidden window has no taskbar button, so its number is gone.
        if let Some(host) = app.try_state::<Host>() {
            number(&window, &host.now());
        }
    }
}

fn window_event(app: &AppHandle, event: &WindowEvent) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    match event {
        WindowEvent::Focused(_) => app.state::<Focus>().0.notify_one(),
        WindowEvent::CloseRequested { api, .. } if stays(&host.now()) => {
            api.prevent_close();
            if let Some(window) = window(app) {
                let _ = window.hide();
            }
            app.state::<Focus>().0.notify_one();
            if host.first_time_in_tray() {
                toast(
                    app,
                    "afterhours keeps working",
                    "Its icon is next to the clock. Quit is in the icon's menu.",
                    None,
                );
            }
        }
        // Nothing is switched on: closing is quitting, but what is open is still closed in order.
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            end(app);
        }
        _ => {}
    }
}

/// Tells the host whether the owner has the window in front of them.
async fn watch_front(app: AppHandle, host: Host) {
    loop {
        host.focused(in_front(&app));
        // Its events are only the occasion: the page's focus is not that of the window, and
        // nothing tells when a dialog over the window is left for another app.
        let focus = app.state::<Focus>();
        let _ = tokio::time::timeout(FRONT_EVERY, focus.0.notified()).await;
        tokio::time::sleep(FRONT_AFTER).await;
    }
}

/// Whether the owner works in the window or in a dialog that belongs to it.
fn in_front(app: &AppHandle) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GA_ROOTOWNER, GetAncestor, GetForegroundWindow,
    };
    // SAFETY: plain calls; Windows gives no window for one that is gone.
    let front = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOTOWNER) };
    app.try_state::<Handle>()
        .is_some_and(|window| window.0 == front as isize)
}

const OPEN: &str = "open";
const PAUSE: &str = "pause";
const QUIT: &str = "quit";

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let host = app.state::<Host>();
    let (now, mut states) = (host.now(), host.states());
    let (label, can) = pause_item(&now);
    let pause = MenuItem::with_id(app, PAUSE, label, can, None::<&str>)?;
    let menu = MenuBuilder::new(app)
        .item(&MenuItem::with_id(app, OPEN, "Open", true, None::<&str>)?)
        .item(&pause)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&MenuItem::with_id(app, QUIT, "Quit", true, None::<&str>)?)
        .build()?;
    let tray = TrayIconBuilder::with_id(WINDOW)
        .icon(
            app.default_window_icon()
                .expect("the app has an icon")
                .clone(),
        )
        .tooltip(tooltip(&now))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            OPEN => show(app),
            PAUSE => {
                let app = app.clone();
                async_runtime::spawn(async move {
                    let host = app.state::<Host>().inner().clone();
                    let done = if works(&host.now()) {
                        host.pause_all().await
                    } else {
                        host.resume_all().await
                    };
                    if let Err(error) = done {
                        tell(&app, &error.text);
                    }
                });
            }
            QUIT => ask_to_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show(tray.app_handle());
            }
        })
        .build(app)?;
    async_runtime::spawn(async move {
        let mut last = (String::new(), ("", false));
        let mut count = 0;
        loop {
            let state = states.now();
            // A window in the tray has no button on the taskbar to show the number on.
            let turns = waiting(&state.turns);
            if turns != count {
                count = turns;
                let icon =
                    badge_of(turns).or_else(|| tray.app_handle().default_window_icon().cloned());
                if let Err(error) = tray.set_icon(icon) {
                    tracing::debug!("no number in the tray: {error}");
                }
            }
            let now = (tooltip(&state), pause_item(&state));
            if now != last {
                let _ = tray.set_tooltip(Some(&now.0));
                let _ = pause.set_text(now.1.0);
                let _ = pause.set_enabled(now.1.1);
                last = now;
            }
            if !states.changed().await {
                return;
            }
        }
    });
    Ok(())
}

/// Asks first while something runs.
fn ask_to_quit(app: &AppHandle) {
    let question = app
        .try_state::<Host>()
        .and_then(|host| quit_question(&host.now()));
    let Some(question) = question else {
        return end(app);
    };
    show(app);
    // The tray's menu works also while the window asks.
    let asks = |app: &AppHandle, on| {
        let asks = app.try_state::<Asks>();
        asks.is_some_and(|asks| asks.0.swap(on, Ordering::SeqCst))
    };
    if asks(app, true) {
        return;
    }
    let handle = app.clone();
    let mut dialog = app
        .dialog()
        .message(question)
        .title("Quit afterhours?")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Quit".into(),
            "Keep working".into(),
        ));
    if let Some(window) = window(app) {
        dialog = dialog.parent(&window);
    }
    dialog.show(move |quit| {
        asks(&handle, false);
        if quit {
            end(&handle);
        }
    });
}

/// Ends the sessions in order, then the app. For the owner it is gone at once: the window and
/// the icon go first, and who starts afterhours now gets one that waits for the data of this one
/// ([`END_WITHIN`]).
fn end(app: &AppHandle) {
    let app = app.clone();
    async_runtime::spawn(async move {
        if let Some(window) = window(&app) {
            let _ = window.hide();
        }
        if let Some(tray) = app.tray_by_id(WINDOW) {
            let _ = tray.set_visible(false);
        }
        let first = app.clone();
        // On the thread that made its window; Windows lets no other take it away.
        let _ = app.run_on_main_thread(move || tauri_plugin_single_instance::destroy(&first));
        if let Some(host) = app.try_state::<Host>() {
            let host = host.inner().clone();
            // In a task of its own: the app ends also when this breaks.
            let closing = async_runtime::spawn(async move { host.close().await });
            if !matches!(
                tokio::time::timeout(END_WITHIN - EXIT_WITHIN, closing).await,
                Ok(Ok(()))
            ) {
                tracing::error!("the projects were not closed in order");
            }
        }
        app.exit(0);
        tokio::time::sleep(EXIT_WITHIN).await;
        // The window's thread hangs. All is saved, and what a session did not finish goes on the
        // next time.
        std::process::exit(0);
    });
}

/// The app cannot start: say why and end.
fn fail(app: &AppHandle, why: &str) {
    let handle = app.clone();
    app.dialog()
        .message(why)
        .title("afterhours cannot start")
        .kind(MessageDialogKind::Error)
        .show(move |_| handle.exit(1));
}

async fn pick_folder(app: &AppHandle) -> Option<PathBuf> {
    let (picked, answer) = oneshot::channel();
    let mut dialog = app.dialog().file().set_title("Open a project's folder");
    if let Some(window) = window(app) {
        dialog = dialog.set_parent(&window);
    }
    dialog.pick_folder(move |folder| {
        let _ = picked.send(folder);
    });
    answer.await.ok()??.into_path().ok()
}

/// Opens what this launch asked for, or a later one, and has the page show it.
async fn open(app: &AppHandle, what: Open) {
    let Some(host) = app.try_state::<Host>() else {
        return;
    };
    let host = host.inner().clone();
    let opened = match what {
        Open::Folder(folder) => host.open_folder(folder).await.map(Some),
        Open::Here(folder) => host.open_here(folder).await,
        Open::Last | Open::Tray => Ok(None),
    };
    let listens = async {
        app.state::<Listens>()
            .0
            .subscribe()
            .wait_for(|on| *on)
            .await
            .is_ok()
    };
    match opened {
        Ok(Some(project)) => {
            let _ = tokio::time::timeout(SHOW_AFTER, listens).await;
            select(app, &project, &Subject::Project, None);
        }
        Ok(None) => {}
        Err(error) => tell(app, &error.text),
    }
}

/// Tells the owner why something did not work that they did not ask for in the page.
fn tell(app: &AppHandle, why: &str) {
    show(app);
    let mut dialog = app
        .dialog()
        .message(why)
        .title("afterhours")
        .kind(MessageDialogKind::Warning);
    if let Some(window) = window(app) {
        dialog = dialog.parent(&window);
    }
    dialog.show(|_| {});
}

#[derive(Clone, serde::Serialize)]
struct Select<'a> {
    project: &'a str,
    subject: &'a Subject,
    /// The turn it is about. A milestone's question shows somewhere else than its merge.
    kind: Option<TurnKind>,
}

fn select(app: &AppHandle, project: &str, subject: &Subject, kind: Option<TurnKind>) {
    let select = Select {
        project,
        subject,
        kind,
    };
    let _ = app.emit("select", select);
}

// What tells the owner that something waits for them.

/// Shows toasts for new turns while the window is not in front, and the taskbar's number.
fn watch_turns(app: AppHandle, host: &Host) {
    let clicked: Arc<Mutex<HashMap<i32, Target>>> = Arc::default();
    let handle = app.clone();
    let targets = Arc::clone(&clicked);
    let _ = app.notification().on_action(move |performed| {
        let target = performed.notification().and_then(|toast| {
            targets
                .lock()
                .expect("toast lock poisoned")
                .remove(&toast.id())
        });
        show(&handle);
        if let Some((project, subject, kind)) = target {
            select(&handle, &project, &subject, Some(kind));
        }
    });
    let mut states = host.states();
    let started = now_unix();
    async_runtime::spawn(async move {
        let mut toasts = Toasts::new(started);
        let mut count = usize::MAX;
        let mut id = 0;
        loop {
            let state = states.now();
            let turns = waiting(&state.turns);
            if turns != count {
                count = turns;
                if let Some(window) = window(&app) {
                    number(&window, &state);
                }
            }
            let new = toasts.fresh(&state.turns, in_front(&app), now_unix());
            if state.notifications {
                for (title, body, target) in toast_texts(&new, &state.projects) {
                    id += 1;
                    if let Some(target) = target {
                        clicked
                            .lock()
                            .expect("toast lock poisoned")
                            .insert(id, target);
                    }
                    toast(&app, &title, &body, Some(id));
                }
            }
            if !states.changed().await {
                return;
            }
        }
    });
}

fn toast(app: &AppHandle, title: &str, body: &str, id: Option<i32>) {
    let mut toast = app.notification().builder().title(title).body(body);
    if let Some(id) = id {
        toast = toast.id(id);
    }
    if let Err(error) = toast.show() {
        tracing::warn!("no toast: {error}");
    }
}

/// The number on the taskbar's button. Whoever sets it, it is the one of the page's list.
fn number(window: &WebviewWindow, state: &AppState) {
    if let Err(error) = window.set_overlay_icon(badge_of(waiting(&state.turns))) {
        tracing::debug!("no number on the taskbar: {error}");
    }
}

fn browse(url: &str) -> std::io::Result<()> {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let (verb, url) = (wide("open"), wide(url));
    // SAFETY: both strings end in a zero and live until the call returns.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            url.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // Documented: above 32 means it worked.
    if result as isize > 32 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

// The rules.

/// Whether closing the window keeps the app in the tray: something is switched on, or a session
/// works or answers.
fn stays(state: &AppState) -> bool {
    works(state) || something_runs(state)
}

fn works(state: &AppState) -> bool {
    any(state, |activity| activity == Activity::Working)
}

fn any(state: &AppState, is: impl Fn(Activity) -> bool) -> bool {
    state.projects.iter().any(|project| is(project.activity))
}

/// What the tray's menu offers, and whether there is anything to do it with. "Resume all" is only
/// for what "Pause all" paused: the owner resumes the others one by one.
fn pause_item(state: &AppState) -> (&'static str, bool) {
    if !works(state) && state.paused_together {
        ("Resume all", true)
    } else {
        ("Pause all", works(state))
    }
}

/// How many things wait for the owner, as the page's list has them: a row for each issue,
/// milestone or project, whatever waits there. Only a milestone can have two, the merge and what
/// its own work asks.
fn waiting(turns: &[Turn]) -> usize {
    let row = |turn: &Turn| {
        let apart = matches!(turn.subject, Subject::Milestone(_)) && turn.kind == TurnKind::Merge;
        (turn.project.clone(), turn.subject.clone(), apart)
    };
    turns.iter().map(row).collect::<HashSet<_>>().len()
}

fn tooltip(state: &AppState) -> String {
    let working = state.working.len();
    let turns = waiting(&state.turns);
    match (working, turns) {
        (0, 0) => "afterhours".to_owned(),
        (0, turns) => format!("afterhours: {turns} for you"),
        (working, 0) => format!("afterhours: {working} working"),
        (working, turns) => format!("afterhours: {working} working, {turns} for you"),
    }
}

/// `None` when nothing runs, so there is nothing to ask. A step that is cut off goes on at the
/// next start, an answer to the owner does not.
fn quit_question(state: &AppState) -> Option<String> {
    let works = match state.working.len() {
        0 => None,
        1 => Some("1 session stops now and goes on when you open afterhours again.".to_owned()),
        n => Some(format!(
            "{n} sessions stop now and go on when you open afterhours again."
        )),
    };
    let answers = match answering(state) {
        0 => None,
        1 => Some("1 session answers you now and will not finish that.".to_owned()),
        n => Some(format!(
            "{n} sessions answer you now and will not finish that."
        )),
    };
    let said: Vec<String> = works.into_iter().chain(answers).collect();
    (!said.is_empty()).then(|| said.join(" "))
}

/// The page's own address, or Vite's while the page is developed. Everything else opens in the
/// owner's browser or not at all.
fn is_the_page(url: &Url) -> bool {
    match url.host_str() {
        Some("tauri.localhost") => true,
        Some("localhost") => cfg!(debug_assertions),
        _ => url.scheme() == "tauri" || url.as_str() == "about:blank",
    }
}

/// Issue texts and transcripts are other people's words, so only these places open. The link is
/// written anew: Windows puts it into the command line of the browser, and what stands in it as
/// a quote or a space would end the argument there.
fn link(text: &str) -> Option<String> {
    let url = Url::parse(text).ok()?;
    let ours = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && matches!(url.host_str(), Some("github.com" | "claude.ai"));
    ours.then(|| url.into())
}

/// Which turns the owner has not been told about.
struct Toasts {
    /// Turns from before are no news: they are on the taskbar's number.
    started: u64,
    known: Vec<(String, Subject, TurnKind, u64)>,
}

impl Toasts {
    fn new(started: u64) -> Self {
        Self {
            started,
            known: Vec::new(),
        }
    }

    /// The turns to tell about. One that came while the owner looked at the window is known.
    fn fresh(&mut self, turns: &[Turn], focused: bool, now: u64) -> Vec<Turn> {
        // The clock was set back: what comes now is new all the same.
        self.started = self.started.min(now);
        let key = |turn: &Turn| {
            (
                turn.project.clone(),
                turn.subject.clone(),
                turn.kind,
                turn.since,
            )
        };
        let new = turns
            .iter()
            .filter(|turn| turn.since >= self.started && !self.known.contains(&key(turn)))
            .filter(|_| !focused)
            .cloned()
            .collect();
        self.known = turns.iter().map(key).collect();
        new
    }
}

/// What a click on a toast shows: the project, and the turn in it.
type Target = (String, Subject, TurnKind);
type Toast = (String, String, Option<Target>);

/// One toast each for up to three, else one for all.
fn toast_texts(turns: &[Turn], projects: &[Project]) -> Vec<Toast> {
    if turns.len() > 3 {
        return vec![(
            format!("{} things wait for you", waiting(turns)),
            "Open afterhours to see them.".to_owned(),
            None,
        )];
    }
    turns
        .iter()
        .map(|turn| {
            let project = projects
                .iter()
                .find(|project| project.id == turn.project)
                .map_or(turn.project.as_str(), |project| &project.name);
            let what = match turn.kind {
                TurnKind::Question => "A question",
                TurnKind::Failed => "Failed",
                TurnKind::Look => "Worth a look",
                TurnKind::Merge => "Ready to merge",
                TurnKind::Paused => "Paused",
                TurnKind::Problem => "A problem",
                TurnKind::WorktreeKept => "A folder was kept",
            };
            let subject = match &turn.subject {
                Subject::Issue(number) => format!("#{number} {}", turn.title),
                Subject::Milestone(_) | Subject::Project => turn.title.clone(),
            };
            (
                format!("{what} in {project}"),
                subject,
                Some((turn.project.clone(), turn.subject.clone(), turn.kind)),
            )
        })
        .collect()
}

const BADGE: u32 = 32;
/// Digits as rows of three pixels, drawn five times as large.
const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b010, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];
/// A plus, for ten and more.
const MORE: [u8; 5] = [0b000, 0b010, 0b111, 0b010, 0b000];

/// The number of turns for the taskbar and the tray; none while nothing waits.
fn badge_of(turns: usize) -> Option<Image<'static>> {
    (turns > 0).then(|| Image::new_owned(badge(turns), BADGE, BADGE))
}

/// That number as RGBA pixels: an amber disc with a digit, or a plus from ten on.
fn badge(turns: usize) -> Vec<u8> {
    const SCALE: u32 = 4;
    let glyph = DIGITS.get(turns).unwrap_or(&MORE);
    let (left, top) = ((BADGE - 3 * SCALE) / 2, (BADGE - 5 * SCALE) / 2);
    let middle = (BADGE as f32 - 1.0) / 2.0;
    let mut pixels = Vec::with_capacity((BADGE * BADGE * 4) as usize);
    for y in 0..BADGE {
        for x in 0..BADGE {
            let ink = x >= left
                && y >= top
                && (x - left) / SCALE < 3
                && (y - top) / SCALE < 5
                && glyph[((y - top) / SCALE) as usize] >> (2 - (x - left) / SCALE) & 1 == 1;
            let distance = (x as f32 - middle).hypot(y as f32 - middle);
            // One pixel of soft edge.
            let cover = (BADGE as f32 / 2.0 - distance).clamp(0.0, 1.0);
            let [r, g, b] = if ink {
                [0x23, 0x16, 0x00]
            } else {
                [0xf4, 0xbc, 0x55]
            };
            pixels.extend([r, g, b, (cover * 255.0) as u8]);
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{IssueRow, Step, Work};

    fn turn(issue: u64, since: u64) -> Turn {
        Turn {
            project: "me/tool".into(),
            subject: Subject::Issue(issue),
            kind: TurnKind::Question,
            title: "Name the flag".into(),
            reason: None,
            since,
        }
    }

    #[test]
    fn a_turn_is_told_once() {
        let mut toasts = Toasts::new(100);
        assert_eq!(toasts.fresh(&[turn(1, 120)], false, 300), [turn(1, 120)]);
        assert!(toasts.fresh(&[turn(1, 120)], false, 300).is_empty());
        assert_eq!(
            toasts.fresh(&[turn(1, 120), turn(2, 130)], false, 300),
            [turn(2, 130)]
        );
    }

    #[test]
    fn a_second_question_of_the_same_issue_is_news() {
        let mut toasts = Toasts::new(100);
        toasts.fresh(&[turn(1, 120)], false, 300);
        toasts.fresh(&[], false, 300);
        assert_eq!(toasts.fresh(&[turn(1, 200)], false, 300), [turn(1, 200)]);
    }

    #[test]
    fn turns_from_before_the_start_or_seen_in_the_window_are_no_news() {
        let mut toasts = Toasts::new(100);
        assert!(toasts.fresh(&[turn(1, 99)], false, 300).is_empty());
        assert!(
            toasts
                .fresh(&[turn(1, 99), turn(2, 110)], true, 300)
                .is_empty()
        );
        assert!(
            toasts
                .fresh(&[turn(1, 99), turn(2, 110)], false, 300)
                .is_empty()
        );
    }

    /// Windows corrects its clock, sometimes by an hour right after the start.
    #[test]
    fn turns_are_told_also_after_the_clock_was_set_back() {
        let mut toasts = Toasts::new(5000);
        assert!(toasts.fresh(&[turn(1, 100)], false, 5010).is_empty());
        let after = [turn(1, 100), turn(2, 1500)];
        assert_eq!(toasts.fresh(&after, false, 1500), [turn(2, 1500)]);
    }

    #[test]
    fn many_turns_at_once_are_one_toast() {
        let turns: Vec<_> = (1..=4).map(|issue| turn(issue, 100)).collect();
        assert_eq!(toast_texts(&turns[..3], &[]).len(), 3);
        let all = toast_texts(&turns, &[]);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].0, "4 things wait for you");
        assert_eq!(toast_texts(&turns[..1], &[])[0].1, "#1 Name the flag");
    }

    /// A milestone's question shows on another page than its merge.
    #[test]
    fn a_click_on_a_toast_goes_to_what_it_tells_about() {
        let question = Turn {
            subject: Subject::Milestone("M1".into()),
            ..turn(1, 100)
        };
        let target = toast_texts(std::slice::from_ref(&question), &[])[0]
            .2
            .clone();
        let there = (question.project, question.subject, TurnKind::Question);
        assert_eq!(target, Some(there));
    }

    #[test]
    fn only_github_and_claude_open() {
        for url in [
            "https://github.com/me/tool/pull/7#discussion_r1",
            "https://claude.ai/settings",
        ] {
            assert_eq!(link(url).as_deref(), Some(url));
        }
        for url in [
            "http://github.com/me",
            "https://github.com.evil.example/x",
            "https://github.com@evil.example/x",
            "https://user@github.com/x",
            "https://github.com:8080/x",
            "file:///C:/Windows/System32/calc.exe",
            "ms-settings:about",
            "javascript:alert(1)",
            "C:\\Windows\\System32\\calc.exe",
            "",
        ] {
            assert_eq!(link(url), None, "{url} opens");
        }
    }

    #[test]
    fn a_link_cannot_give_the_browser_arguments() {
        for url in [
            "https://github.com/a\" --load-extension=\"C:\\x",
            " https://github.com/a b?q=\"c d\"#\"e f\"\n",
            "https:\\\\github.com\\a\t\"b",
        ] {
            let link = link(url).unwrap();
            assert!(link.starts_with("https://github.com/a"), "{link}");
            assert!(!link.contains(['"', ' ', '\\', '\n', '\t']), "{link}");
        }
    }

    #[test]
    fn the_window_stays_on_its_own_page() {
        let page = |url: &str| is_the_page(&Url::parse(url).unwrap());
        assert!(page("http://tauri.localhost/"));
        assert!(!page("https://github.com/me/tool"));
        assert!(!page("https://evil.example/"));
    }

    fn state(activities: &[Activity]) -> AppState {
        let project = |activity: &Activity| Project {
            activity: *activity,
            ..Project::default()
        };
        AppState {
            projects: activities.iter().map(project).collect(),
            ..AppState::default()
        }
    }

    #[test]
    fn the_tray_offers_what_can_be_done() {
        use Activity::{Off, Paused, Pausing, Working};
        assert_eq!(pause_item(&state(&[])), ("Pause all", false));
        assert_eq!(pause_item(&state(&[Off])), ("Pause all", false));
        assert_eq!(pause_item(&state(&[Paused, Working])), ("Pause all", true));
        // The owner paused these one by one, and resumes them so.
        assert_eq!(pause_item(&state(&[Off, Paused])), ("Pause all", false));
        let together = |activities: &[Activity]| AppState {
            paused_together: true,
            ..state(activities)
        };
        let resume = ("Resume all", true);
        assert_eq!(pause_item(&together(&[Off, Paused])), resume);
        assert_eq!(pause_item(&together(&[Pausing])), resume);
        let works = together(&[Paused, Working]);
        assert_eq!(pause_item(&works), ("Pause all", true));
    }

    #[test]
    fn a_thing_with_two_reasons_to_wait_counts_once() {
        let on = |subject: &Subject, kind| Turn {
            subject: subject.clone(),
            kind,
            ..turn(1, 100)
        };
        let project = Subject::Project;
        let milestone = Subject::Milestone("M1".into());
        let paused = [
            on(&project, TurnKind::Problem),
            on(&project, TurnKind::Paused),
        ];
        assert_eq!(waiting(&paused), 1);
        // These two are rows of their own: the click goes to different places.
        let round = [
            on(&milestone, TurnKind::Question),
            on(&milestone, TurnKind::Merge),
        ];
        assert_eq!(waiting(&round), 2);
        let mut elsewhere = turn(1, 100);
        elsewhere.project = "me/engine".into();
        assert_eq!(waiting(&[turn(1, 100), turn(2, 100), elsewhere]), 3);
        let state = AppState {
            turns: paused.to_vec(),
            ..AppState::default()
        };
        assert_eq!(tooltip(&state), "afterhours: 1 for you");
    }

    #[test]
    fn closing_the_window_keeps_the_app_only_while_there_is_work() {
        use Activity::{Off, Paused, Working};
        assert!(stays(&state(&[Off, Working])));
        assert!(!stays(&state(&[Off, Paused])));
        assert!(!stays(&state(&[])));
        assert!(stays(&answers(1, 0)), "a session answers the owner");
    }

    /// Nothing is on, so many issues run and so many sessions answer the owner.
    fn answers(answering: usize, running: usize) -> AppState {
        let row = |number: usize| -> IssueRow {
            serde_json::from_value(serde_json::json!({
                "number": number, "title": "", "url": "", "status": "failed", "reason": null,
                "question": null, "since": null, "step": null, "pr": null, "steps": [],
                "actions": [],
                "talk": { "transcript": "implement-1.jsonl", "since": 0, "terminal": false },
            }))
            .unwrap()
        };
        let mut state = state(&[Activity::Off]);
        state.projects[0].loose = (0..answering).map(row).collect();
        let work = Work {
            project: "a".into(),
            subject: Subject::Issue(1),
            title: String::new(),
            step: Step::Review,
            since: 0,
            now: None,
        };
        state.working = vec![work; running];
        state
    }

    #[test]
    fn quitting_asks_only_while_something_runs() {
        assert_eq!(quit_question(&answers(0, 0)), None);
        let asks = |answering, running| quit_question(&answers(answering, running)).unwrap();
        assert!(asks(0, 1).starts_with("1 session stops"));
        assert!(asks(0, 2).starts_with("2 sessions stop"));
        assert_eq!(
            asks(1, 0),
            "1 session answers you now and will not finish that."
        );
        assert!(asks(2, 1).contains("again. 2 sessions answer you"));
    }

    #[test]
    fn the_badge_is_round_and_shows_its_number() {
        let pixel = |pixels: &[u8], x: u32, y: u32| {
            let at = ((y * BADGE + x) * 4) as usize;
            <[u8; 4]>::try_from(&pixels[at..at + 4]).unwrap()
        };
        let one = badge(1);
        assert_eq!(one.len(), (BADGE * BADGE * 4) as usize);
        assert_eq!(pixel(&one, 0, 0)[3], 0);
        assert_eq!(pixel(&one, 16, 16), [0x23, 0x16, 0x00, 255]);
        assert_ne!(one, badge(2));
        assert_eq!(badge(10), badge(250));
    }

    #[test]
    fn the_tray_shows_the_number_only_while_something_waits() {
        let shown = |turns| badge_of(turns).map(|icon| icon.rgba().to_vec());
        assert_eq!(shown(0), None, "the app's own icon");
        assert_eq!(shown(3), Some(badge(3)));
        assert_eq!(shown(12), Some(badge(12)));
    }
}
