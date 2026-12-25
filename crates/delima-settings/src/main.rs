//! `delima-settings`: the desktop control panel, built on Tupai.
//!
//! One window, one sidebar, one page stack. Every preference is written through
//! [`tupai::ThemeManager`], which persists `appearance.conf`; `delima-shell`
//! watches that file and repaints live, so this app never talks to the shell.

use std::rc::Rc;

use delima_settings::about_probe;
use delima_settings::ipc::CompositorBridge;
use delima_settings::{Page, PageGroup, probe_waydroid, probe_win, resolve_page};
use gtk::prelude::*;
use gtk::{ScrolledWindow, SearchEntry, Stack, glib};
use tupai::{SidebarItem, ThemeManager, TupaiApplication, TupaiSidebar, TupaiWindow};

mod about_page;
mod accounts_page;
mod appearance;
mod apps_page;
mod audio_page;
mod bluetooth_page;
mod controller_page;
mod display_page;
mod greeter_page;
mod input_page;
mod network_page;
mod power_page;
mod ui;
mod waydroid_page;
mod win_page;
mod workspaces;

const APP_ID: &str = "io.delima.DelimaSettings";
/// Minimum window size floor: fits a 720p work area with the largest panel.
const MIN_WINDOW_SIZE: (i32, i32) = (760, 420);

/// Command line, parsed without extra dependencies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    /// Page to open first (`appearance`, `accounts`, `apps`, `display`, `audio`,
    /// `network`, `bluetooth`, `input`, `power`, `workspaces`, `greeter`,
    /// `waydroid`, `win`, `about`).
    page: Option<String>,
    /// Print usage and exit.
    help: bool,
}

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--page" => options.page = args.next(),
                "--help" | "-h" => options.help = true,
                other if other.starts_with("--page=") => {
                    options.page = Some(other["--page=".len()..].to_string());
                }
                _ => {}
            }
        }
        options
    }
}

fn usage() -> &'static str {
    "\
DELIMA settings

USAGE:
    delima-settings [OPTIONS]

OPTIONS:
    --page <NAME>   Open a page: appearance, wallpaper, desktop, shortcuts,
                    mouse, controller, privacy, accounts, apps, display, audio,
                    network, bluetooth, input, power, workspaces, greeter,
                    waydroid, win, about
    -h, --help      Show this help

Waydroid and `win` exist only when Waydroid / Wine or Proton is installed.
Audio, network and Bluetooth always exist: without wpctl/pactl, nmcli or
org.bluez they show a clearly labelled sample readout. Accounts reads
AccountsService and falls back to local /etc/passwd human accounts without
administrator access.
"
}

fn main() -> glib::ExitCode {
    let options = Options::parse(std::env::args().skip(1));
    if options.help {
        print!("{}", usage());
        return glib::ExitCode::SUCCESS;
    }

    let app = TupaiApplication::new(APP_ID);
    let requested = options.page.clone();
    app.connect_activate(move |gtk_app, theme| {
        build(gtk_app, theme, requested.as_deref());
    });
    // Hand GTK only the program name: our parser owns `--page`, otherwise
    // GApplication rejects it before activation.
    let program = std::env::args()
        .next()
        .unwrap_or_else(|| "delima-settings".to_string());
    app.application().run_with_args(&[program])
}

/// Builds the window, its sidebar and every page this machine can show.
fn build(application: &gtk::Application, theme: &ThemeManager, requested: Option<&str>) {
    // External GTK3/GTK4/Libadwaita apps read their own config files; keep them
    // in step with every appearance write this window makes.
    delima_settings::follow_external_gtk(theme);

    let waydroid = probe_waydroid();
    let win = probe_win();
    let start = resolve_page(requested, waydroid.installed, win.available());
    let bridge = CompositorBridge::connect();

    let window = TupaiWindow::new(application, tupai::i18n::tr_static("settings.window.title"));
    // A floor, not a fixed size: the default from `TupaiWindow` is already
    // fitted to the monitor, and this only keeps the sidebar + page readable
    // when a compositor configures the window smaller.
    window
        .window()
        .set_size_request(MIN_WINDOW_SIZE.0, MIN_WINDOW_SIZE.1);
    window.header().set_subtitle(Some("Desktop preferences"));
    // The sidebar brand already names the application, so the header names the
    // page instead of printing "Settings" twice. The toplevel title stays
    // "Settings" for the compositor and the taskbar.
    window.header().set_title(start.title());

    let sidebar = TupaiSidebar::new();
    // Compact live filter under the brand: Ctrl+F focuses it, and typing hides
    // non-matching rows and any section left empty.
    let search = SearchEntry::new();
    search.set_placeholder_text(Some(tupai::i18n::tr_static("settings.search_placeholder")));
    search.set_margin_top(6);
    search.set_margin_bottom(4);
    search.set_margin_start(10);
    search.set_margin_end(10);
    sidebar.widget().prepend(&search);
    sidebar.add_brand(
        tupai::i18n::tr_static("settings.window.title"),
        tupai::i18n::tr_static("settings.window.subtitle"),
    );

    let stack = Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(150)
        .hexpand(true)
        .vexpand(true)
        .build();

    let mut nav: Vec<(Page, SidebarItem)> = Vec::new();
    let mut headings: Vec<(PageGroup, gtk::Label)> = Vec::new();
    for (group, pages) in Page::grouped_available(waydroid.installed, win.available()) {
        sidebar.add_heading(group.title());
        if let Some(heading) = find_heading(sidebar.widget().upcast_ref(), group.title()) {
            headings.push((group, heading));
        }
        for page in pages {
            let host = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let weak = stack.downgrade();
            let theme = theme.clone();
            let lazy_window = window.clone();
            let bridge = bridge.clone();
            let waydroid = waydroid.clone();
            let win = win.clone();
            host.connect_map(move |host| {
                if host.first_child().is_some() {
                    return;
                }
                let Some(stack) = weak.upgrade() else { return };
                let window = lazy_window.clone();
                let theme = &theme;
                let body = match page {
                    Page::Desktop => appearance::desktop(&window, theme),
                    Page::Wallpaper => appearance::wallpapers(&window, theme),
                    Page::Mouse => input_page::pointer(theme, &bridge),
                    Page::Controller => controller_page::build(),
                    Page::Shortcuts => workspaces::shortcuts(&bridge),
                    Page::Privacy => workspaces::privacy(),
                    Page::Appearance => appearance::build(&window, theme),
                    Page::Accounts => accounts_page::build(),
                    Page::DefaultApps => apps_page::build(),
                    Page::Display => display_page::build(&bridge),
                    Page::Audio => audio_page::build(),
                    Page::Network => network_page::build(&stack),
                    Page::Bluetooth => bluetooth_page::build(&window, &stack),
                    Page::Input => input_page::build(theme, &bridge),
                    Page::Power => power_page::build(),
                    Page::Workspaces => workspaces::build(),
                    Page::Greeter => greeter_page::build(&window, theme),
                    Page::Waydroid => waydroid_page::build(&waydroid),
                    Page::Win => win_page::build(&win),
                    Page::About => about_page::build(),
                };
                host.append(&body);
            });
            stack.add_named(&scrolled(&host), Some(page.id()));
            let item = sidebar.add_item(page.icon(), page.title());
            {
                let stack = stack.clone();
                let header = window.header().clone();
                let id = page.id();
                item.connect_activated(move || {
                    stack.set_visible_child_name(id);
                    header.set_title(page.title());
                });
            }
            nav.push((page, item));
        }
    }

    let nav = Rc::new(nav);
    let headings = Rc::new(headings);
    {
        let nav = Rc::clone(&nav);
        let headings = Rc::clone(&headings);
        search.connect_search_changed(move |entry| {
            apply_search_filter(&entry.text(), &nav, &headings);
        });
    }

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let search = search.clone();
        keys.connect_key_pressed(move |_, keyval, _, state| {
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            if ctrl && (keyval == gtk::gdk::Key::f || keyval == gtk::gdk::Key::F) {
                search.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    window.window().add_controller(keys);

    window.set_sidebar(&sidebar);
    window.content().set_spacing(0);
    window.content().append(&stack);

    for (page, item) in nav.iter() {
        if *page == start {
            item.set_selected(true);
            stack.set_visible_child_name(page.id());
        }
    }
    window.present();
}

/// Finds a sidebar section heading by its text.
fn find_heading(widget: &gtk::Widget, text: &str) -> Option<gtk::Label> {
    if let Some(label) = widget.downcast_ref::<gtk::Label>()
        && label.has_css_class("tupai-sidebar-heading")
        && label.label() == text
    {
        return Some(label.clone());
    }
    let mut child = widget.first_child();
    while let Some(current) = child {
        if let Some(found) = find_heading(&current, text) {
            return Some(found);
        }
        child = current.next_sibling();
    }
    None
}

/// Shows rows matching `query` and hides headings whose group has no match.
fn apply_search_filter(
    query: &str,
    nav: &[(Page, SidebarItem)],
    headings: &[(PageGroup, gtk::Label)],
) {
    let mut visible_groups: Vec<PageGroup> = Vec::new();
    for (page, item) in nav {
        let visible = page.matches_query(query);
        item.widget().set_visible(visible);
        if visible && !visible_groups.contains(&page.group()) {
            visible_groups.push(page.group());
        }
    }
    for (group, heading) in headings {
        heading.set_visible(visible_groups.contains(group));
    }
}

/// Wraps a page body in the scrolling viewport the stack hosts.
fn scrolled(content: &impl IsA<gtk::Widget>) -> ScrolledWindow {
    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .build();
    scroller.set_child(Some(content));
    if let Some(viewport) = scroller.child().and_downcast::<gtk::Viewport>() {
        // Focusing a control inside the page (toggling a switch, editing a
        // spin button) must not make GTK jump the viewport back to the top.
        viewport.set_scroll_to_focus(false);
    }
    scroller
}

#[cfg(test)]
mod tests {
    use super::{MIN_WINDOW_SIZE, Options, apply_search_filter, find_heading};
    use delima_settings::{Page, PageGroup};
    use gtk::prelude::*;
    use tupai::TupaiSidebar;

    fn parse(args: &[&str]) -> Options {
        Options::parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn settings_minimum_fits_a_720p_work_area() {
        // 720 - 46 (Large panel) = 674px of usable height.
        assert!(
            MIN_WINDOW_SIZE.1 <= 720 - 46,
            "Settings minimum height {} must fit under the panel on 720p",
            MIN_WINDOW_SIZE.1
        );
        assert!(MIN_WINDOW_SIZE.0 <= 1280);
    }

    #[test]
    fn parses_page_in_both_forms() {
        assert_eq!(parse(&["--page", "power"]).page.as_deref(), Some("power"));
        assert_eq!(parse(&["--page=win"]).page.as_deref(), Some("win"));
        assert_eq!(parse(&[]).page, None);
    }

    #[test]
    fn help_and_unknown_arguments_are_tolerated() {
        assert!(parse(&["--help"]).help);
        assert!(parse(&["-h"]).help);
        let options = parse(&["--nope", "stray", "--page", "appearance"]);
        assert_eq!(options.page.as_deref(), Some("appearance"));
        assert!(!options.help);
    }

    #[test]
    fn audio_and_network_pages_are_named_in_the_usage_text() {
        let usage = super::usage();
        assert!(usage.contains("display"));
        assert!(usage.contains("audio"));
        assert!(usage.contains("network"));
        assert!(usage.contains("bluetooth"));
        assert!(usage.contains("input"));
        assert!(usage.contains("apps"));
        assert!(usage.contains("accounts"));
        assert!(usage.contains("about"));
    }

    #[test]
    fn the_sidebar_brand_is_the_only_settings_title() {
        // The header now names the page; the window keeps the app name for the
        // taskbar, so "Settings" is printed exactly once in the chrome.
        use delima_settings::Page;
        assert_eq!(Page::Appearance.title(), "Appearance");
        assert_eq!(Page::Display.title(), "Display");
        assert_eq!(Page::Power.title(), "Power");
        assert_eq!(Page::Input.title(), "Language & Keyboard");
        assert_eq!(Page::Workspaces.title(), "Workspaces");
        assert_ne!(Page::Appearance.title(), "Settings");
        assert_eq!(Page::Audio.title(), "Audio");
        assert_eq!(Page::Network.title(), "Network");
        assert_eq!(Page::Accounts.title(), "Accounts");
    }

    #[gtk::test]
    fn sidebar_search_filters_rows_and_headings_and_clears_cleanly() {
        if gtk::init().is_err() || gtk::gdk::Display::default().is_none() {
            return;
        }
        let sidebar = TupaiSidebar::new();
        let mut nav = Vec::new();
        let mut headings: Vec<(PageGroup, gtk::Label)> = Vec::new();
        for (group, pages) in Page::grouped_available(false, false) {
            sidebar.add_heading(group.title());
            let heading = find_heading(sidebar.widget().upcast_ref(), group.title())
                .expect("heading was added");
            headings.push((group, heading));
            for page in pages {
                nav.push((page, sidebar.add_item(page.icon(), page.title())));
            }
        }

        apply_search_filter("fps", &nav, &headings);
        let display = nav
            .iter()
            .find(|(page, _)| *page == Page::Display)
            .map(|(_, item)| item.widget().clone())
            .unwrap();
        let appearance = nav
            .iter()
            .find(|(page, _)| *page == Page::Appearance)
            .map(|(_, item)| item.widget().clone())
            .unwrap();
        assert!(display.is_visible());
        assert!(!appearance.is_visible());
        for (group, heading) in &headings {
            assert_eq!(
                heading.is_visible(),
                *group == PageGroup::Hardware,
                "heading for {group:?} visibility"
            );
        }

        apply_search_filter("", &nav, &headings);
        for (_, item) in &nav {
            assert!(item.widget().is_visible(), "clearing restores every row");
        }
        for (_, heading) in &headings {
            assert!(heading.is_visible(), "clearing restores every heading");
        }
    }
}
