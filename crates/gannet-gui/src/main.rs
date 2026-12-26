//! `gannet-gui`: the gannet desktop window.
#![forbid(unsafe_code)]
// No console window behind the GUI on Windows, in debug builds either: they
// are opened from Explorer too. To read a debug build's messages, redirect
// them: `gannet-gui 2> log.txt`.
#![windows_subsystem = "windows"]

use gannet_api::Endpoint;
use gannet_gui::agent_link::AgentLink;
use gannet_gui::agent_update::AgentUpdater;
use gannet_gui::args::{Args, Task};
use gannet_gui::jobs_view::{AgentStarter, JobsView};
#[cfg(any(windows, target_os = "linux"))]
use gannet_gui::one_window::{Ask, First};
use gannet_gui::prefs::{self, DEFAULT_SIZE, MIN_SIZE, Prefs};
use gannet_gui::updates::{self, Updater};
use gpui_kit::{
    AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowDecorations,
    WindowOptions, px, size,
};

fn main() {
    // An AppImage is unmounted once its window is closed, whatever was
    // started from it.
    #[cfg(target_os = "linux")]
    if let Err(e) = gannet_sys::inherited::keep_from_children() {
        eprintln!("gannet-gui: {e}");
    }
    let Some(args) = Args::read(std::env::args_os().skip(1)) else {
        eprintln!("{}", gannet_gui::args::USAGE);
        std::process::exit(2);
    };
    #[cfg(any(windows, target_os = "linux"))]
    let pasted = paste_task(&args);
    let own = args.api.is_none();
    // Before anything that takes a while: a second start is soon over, and
    // what it asks for waits here until the window is there.
    #[cfg(any(windows, target_os = "linux"))]
    let first = (own && args.task != Task::StartAgent)
        .then(|| first_window(&args, &pasted))
        .flatten();
    // The mark is held until the program ends.
    #[cfg(any(windows, target_os = "linux"))]
    let (_one, asks) = first.unzip();
    #[cfg(windows)]
    let clicks = (own && args.task != Task::StartAgent)
        .then(explorer_clicks)
        .flatten();
    #[cfg(not(windows))]
    let clicks = None;
    let endpoint = args.api.map_or_else(Endpoint::default_for_user, Endpoint);
    if own {
        let runs = gannet_gui::autostart::ensure_agent(&endpoint);
        if args.task == Task::StartAgent {
            std::process::exit(if runs { 0 } else { 1 });
        }
    }
    // Pasted copies leave the notices to an open window; held until the
    // program ends.
    #[cfg(any(windows, target_os = "linux"))]
    let _mark = own.then(|| gannet_sys::mark::Mark::hold(gannet_gui::paste::WINDOW_MARK));
    #[cfg(windows)]
    if own && gannet_gui::paste::key_on() {
        let _ = gannet_gui::paste::ensure_key();
    }
    // Only the user's own agent can be started from here: one given with
    // --api was started some other way.
    let starter = (endpoint == Endpoint::default_for_user()
        && gannet_gui::autostart::bundled_agent().is_some())
    .then(|| {
        let endpoint = endpoint.clone();
        std::sync::Arc::new(move || gannet_gui::autostart::ensure_agent(&endpoint)) as AgentStarter
    });
    let updater = agent_updater(&endpoint);
    let installer = installer(&endpoint);
    let link = match AgentLink::start(endpoint) {
        Ok(link) => link,
        Err(e) => {
            eprintln!("gannet-gui: cannot start: {e}");
            std::process::exit(1);
        }
    };
    gpui_kit::application()
        // The whole icon catalog (the pin, clocks and the like are not in the
        // default bundle).
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            // Before any window: Windows shows notifications under this name.
            cx.set_app_identity("gannet.gui", "gannet");
            gpui_kit::init(cx);
            // Where the window was last time, if that is still on a screen.
            let prefs = Prefs::load(prefs::default_path());
            let screens: Vec<_> = cx.displays().iter().map(|d| d.bounds()).collect();
            let bounds = prefs.restored_bounds(&screens).unwrap_or_else(|| {
                Bounds::centered(None, size(px(DEFAULT_SIZE.0), px(DEFAULT_SIZE.1)), cx)
            });
            let window_bounds = if prefs.maximized {
                WindowBounds::Maximized(bounds)
            } else {
                WindowBounds::Windowed(bounds)
            };
            cx.set_global(prefs);
            cx.set_global(gannet_gui::firewall::Firewall::of_this_pc());
            // gannet draws its own title bar (with the window buttons). Linux
            // desktops have to be asked to leave theirs out: they add it by
            // default, and then the buttons in gannet's are left out.
            let options = WindowOptions {
                window_decorations: Some(WindowDecorations::Client),
                titlebar: Some(TitlebarOptions {
                    title: Some("gannet".into()),
                    ..gpui_kit::component::TitleBar::title_bar_options()
                }),
                window_bounds: Some(window_bounds),
                window_min_size: Some(size(px(MIN_SIZE.0), px(MIN_SIZE.1))),
                ..gpui_kit::component::TitleBar::window_options()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    let mut view = JobsView::new(link, window, cx);
                    view.opened_at(bounds.size);
                    if let Some(starter) = starter {
                        view.set_agent_starter(starter);
                    }
                    if let Some(updater) = updater {
                        view.set_agent_updater(updater);
                    }
                    view.look_for_updates(updates::published(), installer, cx);
                    if let Some(clicks) = clicks {
                        view.copy_what_comes(clicks, window, cx);
                    }
                    if let Some(job) = args.job {
                        view.open_detail(job, window, cx);
                    }
                    #[cfg(any(windows, target_os = "linux"))]
                    {
                        view.copy_here(pasted, window, cx);
                        if let Some(asks) = asks {
                            view.show_what_comes(asks, window, cx);
                        }
                    }
                    view
                })
            })
            .detach_and_log_err(cx);
        });
}

/// Makes this the one window. If there is one already, that shows what this
/// was started for, and this program ends. `None` if this window stands by
/// itself.
#[cfg(any(windows, target_os = "linux"))]
fn first_window(args: &Args, pasted: &[std::path::PathBuf]) -> Option<First> {
    let ask = Ask {
        job: args.job,
        files: pasted
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
    };
    match gannet_gui::one_window::claim(&ask) {
        Ok(Some(first)) => Some(first),
        // Windows has a click for this program, and found no other to take it.
        Ok(None) if args.for_click => None,
        Ok(None) => std::process::exit(0),
        Err(e) => {
            eprintln!("gannet-gui: can't tell whether a window is open: {e}");
            None
        }
    }
}

/// What is done without a window: such a task ends the program. Returns the
/// files to begin a transfer with, if the window opens for some.
#[cfg(any(windows, target_os = "linux"))]
fn paste_task(args: &Args) -> Vec<std::path::PathBuf> {
    use gannet_gui::paste;
    match &args.task {
        Task::Window | Task::StartAgent => return Vec::new(),
        Task::Paste(folder) => {
            // For scripts.
            let arrived = paste::run(folder, args.api.as_deref());
            std::process::exit(if arrived { 0 } else { 1 });
        }
        #[cfg(not(windows))]
        Task::PasteKey => {}
        #[cfg(windows)]
        Task::PasteKey => {
            if let Err(e) = paste::run_key(args.api.clone()) {
                paste::tell(&format!(
                    "The shortcut that pastes with gannet doesn't work: {e}"
                ));
            }
        }
        Task::PasteSomewhere => match gannet_sys::clipboard::files() {
            #[cfg(windows)]
            Ok(Some(files)) if args.api.is_none() && paste::hand_to_window(&files.paths) => {}
            Ok(Some(files)) => return files.paths,
            Ok(None) => paste::tell("There are no files on the clipboard. Copy some first."),
            Err(e) => paste::tell(&format!("The clipboard can't be read: {e}")),
        },
    }
    std::process::exit(0);
}

/// What is selected when the entry in Explorer's menu is clicked. Asked for
/// before anything else: Explorer waits while a click starts this window. Only
/// for the user's own agent, as that is where the entry copies.
#[cfg(windows)]
fn explorer_clicks() -> Option<tokio::sync::mpsc::UnboundedReceiver<Vec<std::path::PathBuf>>> {
    gannet_gui::explorer_menu::clicks()
        .inspect_err(|e| eprintln!("gannet-gui: Explorer's menu won't reach this window: {e}"))
        .ok()
}

/// Updates this gannet. As with the agent, only from the user's own window.
fn installer(endpoint: &Endpoint) -> Updater {
    if *endpoint != Endpoint::default_for_user() {
        return Err("This window was opened for another agent, with --api.");
    }
    let prefs = prefs::default_path().ok_or("There is no folder for downloads.")?;
    gannet_update::installer(&prefs.with_file_name("updates"))
}

/// Replaces an older agent on `endpoint`: from an AppImage, and only the
/// user's own agent, as with starting one.
#[cfg(target_os = "linux")]
fn agent_updater(endpoint: &Endpoint) -> Option<AgentUpdater> {
    if *endpoint != Endpoint::default_for_user() {
        return None;
    }
    let agent = gannet_gui::agent_update::AppImageAgent::of_this_window()?;
    let endpoint = endpoint.clone();
    Some(std::sync::Arc::new(move |listen: &str| {
        agent.update(&endpoint, listen)
    }))
}

#[cfg(not(target_os = "linux"))]
fn agent_updater(_: &Endpoint) -> Option<AgentUpdater> {
    None
}
