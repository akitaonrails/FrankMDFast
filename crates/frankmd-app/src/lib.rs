//! FrankMD desktop app: the only crate that links GPUI / gpui-kit.
//!
//! This crate is deliberately thin: it wires GUI-free crates to GPUI views.
//! Domain logic never lives here (see docs/architecture.md, "the GUI-free rule").
//! It is a library so headless GPUI tests in `tests/` can reach the views:
//! [`ui::Shell`] is the root view, [`ui::actions::install_keymap`] the keymap.

pub mod assets;
pub mod bridge;
pub mod cli;
pub mod dialogs;
pub mod editor;
pub mod preview;
pub mod scale;
pub mod ui;

/// App-owned files outside every vault (XDG state dir, IPC socket).
///
/// HP-004 routes filesystem *mutations of notes* through `frankmd-fs`, which
/// has no API for the app's own directories; these two helpers are the only
/// direct std::fs mutations in the app and never touch a vault.
pub(crate) mod app_fs {
    use std::path::Path;

    /// `mkdir -p` an app-owned directory (mode 0700 on Unix).
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    /// Remove a stale socket file of a previous instance.
    #[cfg(unix)]
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn remove_stale_socket(path: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser as _;
use frankmd_config::EnvSnapshot;
use frankmd_config::dirs::AppDirs;
use gpui_kit::*;

/// Wayland app_id / X11 WM_CLASS; must match `frankmdfast.desktop` (OM-006).
pub const APP_ID: &str = "frankmdfast";

/// Parse the CLI and run the app until the last window closes.
pub fn run() -> anyhow::Result<()> {
    let cli = cli::Cli::parse();
    init_tracing();
    tracing::info!(?cli, "starting FrankMDFast");

    let env = EnvSnapshot::capture();
    let dirs = AppDirs::discover().ok_or_else(|| anyhow::anyhow!("no home directory"))?;
    let home = env.present("HOME").map(PathBuf::from);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let notes_path = env.present("NOTES_PATH").map(PathBuf::from);
    let launch = cli::resolve_launch(
        cli.path.as_deref(),
        &cwd,
        notes_path.as_deref(),
        home.as_deref(),
    );

    // Single instance (OM-021): hand the request to a running FrankMD.
    let socket = cli::socket_path(env.present("XDG_RUNTIME_DIR").map(Path::new), &dirs.state);
    if !cli.new_instance && cli::forward(&socket, &launch) {
        tracing::info!("forwarded to the running instance");
        return Ok(());
    }

    let (tx, rx) = async_channel::unbounded::<cli::Launch>();
    let url_tx = tx.clone();
    if let Err(err) = cli::listen(&socket, move |l| {
        let _ = tx.send_blocking(l);
    }) {
        tracing::warn!(%err, "single-instance socket unavailable");
    }

    let locale = cli.locale.clone();
    // Resolved before the event loop starts: fc-match is a process spawn.
    let (ui_font, mono_font) = ui::fonts::resolve_system_fonts();
    let ctx = LaunchContext {
        dirs,
        env,
        home,
        locale,
    };
    // macOS relaunch with every window closed (Dock/Launchpad/Finder click):
    // reopen the last vault instead of sitting there as a zombie (#3).
    let reopen = (ctx.clone(), launch.clone());
    let app = gpui_kit::application().with_assets(assets::FrankAssets);
    app.on_reopen(move |cx| reopen.0.open(reopen.1.clone(), cx));
    // macOS "Open With" (Finder double-click) sends the file as an Apple
    // Event, never in argv; queue it like a forwarded second instance.
    let (url_notes, url_home) = (notes_path, ctx.home.clone());
    app.on_open_urls(move |urls| {
        for path in urls.iter().filter_map(|url| cli::file_url_path(url)) {
            let _ = url_tx.send_blocking(cli::resolve_launch(
                Some(&path),
                &cwd,
                url_notes.as_deref(),
                url_home.as_deref(),
            ));
        }
    });
    let default_launch = cli.path.is_none();
    app.run(move |cx| {
        // A Finder launch delivers its file before the app finishes
        // launching: open that instead of the default vault, not next to it.
        let launch = match rx.try_recv() {
            Ok(first) if default_launch => first,
            Ok(first) => {
                ctx.open(first, cx);
                launch
            }
            Err(_) => launch,
        };
        gpui_kit::init(cx);
        cx.set_global(bridge::theme::SystemFonts {
            ui: ui_font.map(Into::into),
            mono: mono_font.map(Into::into),
        });
        ui::actions::install_keymap(cx);
        dialogs::media::init(cx);
        match frankmd_net::NetRuntime::new() {
            Ok(rt) => cx.set_global(bridge::tokio::NetRuntimeGlobal(Arc::new(rt))),
            Err(err) => tracing::error!(%err, "network runtime unavailable"),
        }
        // Without a menu bar macOS has no ⌘Q key equivalent (#4); the
        // Quit item's ⌘Q comes from the keymap binding above.
        cx.set_menus(vec![Menu {
            name: "FrankMDFast".into(),
            items: vec![MenuItem::action("Quit FrankMDFast", ui::actions::Quit)],
            disabled: false,
        }]);
        cx.activate(true);
        ctx.open(launch, cx);
        let ctx = ctx.clone();
        cx.spawn(async move |cx| {
            while let Ok(launch) = rx.recv().await {
                cx.update(|cx| ctx.open(launch, cx));
            }
        })
        .detach();
    });
    Ok(())
}

/// What every window of this process shares.
#[derive(Clone)]
struct LaunchContext {
    dirs: AppDirs,
    env: EnvSnapshot,
    home: Option<PathBuf>,
    locale: Option<String>,
}

impl LaunchContext {
    /// Focus the window already showing `launch.vault_root` (opening the
    /// note there), or open a new window for it.
    fn open(&self, launch: cli::Launch, cx: &mut App) {
        for handle in cx.windows() {
            let Some(root) = handle.downcast::<gpui_kit::base::Root>() else {
                continue;
            };
            let found = root.update(cx, |root, window, cx| {
                let Ok(shell) = root.view().clone().downcast::<ui::Shell>() else {
                    return false;
                };
                let same = shell.read(cx).vault_root() == launch.vault_root;
                if same {
                    window.activate_window();
                    if let Some(open) = launch.open.clone() {
                        shell.update(cx, |shell, cx| shell.open_argument(&open, window, cx));
                    }
                }
                same
            });
            if found.unwrap_or(false) {
                return;
            }
        }
        let real = launch
            .vault_root
            .canonicalize()
            .unwrap_or_else(|_| launch.vault_root.clone());
        let config = ui::ShellConfig {
            state_dir: self.dirs.vault_state(&real),
            vault_root: launch.vault_root,
            env: self.env.clone(),
            open: launch.open,
            clock: Arc::new(frankmd_core::SystemClock),
            omarchy: self
                .home
                .as_deref()
                .map(frankmd_theme::OmarchyPaths::from_home),
            watch: true,
            locale: self.locale.clone(),
            trash_dir: None,
            global_config: Some(frankmd_config::global::global_config_path(&self.dirs)),
            app_prefs: Some(
                self.dirs
                    .state
                    .join(frankmd_workspace::app_prefs::APP_PREFS_FILE),
            ),
        };
        let options = WindowOptions {
            app_id: Some(APP_ID.into()),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1280.), px(800.)),
                cx,
            ))),
            ..gpui_kit::component::TitleBar::window_options()
        };
        if let Err(err) = gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| ui::Shell::new(config, window, cx))
        }) {
            tracing::error!(%err, "failed to open window");
        }
    }
}

fn init_tracing() {
    use tracing_subscriber::{EnvFilter, fmt};
    let filter = EnvFilter::try_from_env("FRANKMD_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = fmt().with_env_filter(filter).try_init();
}
