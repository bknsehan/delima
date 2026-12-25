//! Resizable secondary window with Tupai chrome.
//!
//! A dialog is a real toplevel, not a `gtk::Dialog`, so it inherits the same
//! rounded corners and glass header as
//! [`TupaiWindow`](crate::TupaiWindow). It is deliberately minimal: a header
//! with a close-only control cluster, a padded content column, and an
//! integrated footer bar so action buttons sit inside the chrome instead of
//! floating below it.

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Label, Orientation, ScrolledWindow, Window, WindowHandle};

use crate::headerbar::TupaiHeaderBar;
use crate::icons::{Glyph, GlyphIcon};

/// A resizable, transient secondary window with Tupai chrome.
#[derive(Clone)]
pub struct TupaiDialog {
    inner: std::rc::Rc<Inner>,
}

/// Shared dialog identity, weak-registered so it can be refreshed globally.
struct Inner {
    window: Window,
    header: TupaiHeaderBar,
    body: GtkBox,
    footer: GtkBox,
    actions: GtkBox,
}

impl TupaiDialog {
    /// Builds a dialog titled `title`, sized `width`×`height`.
    ///
    /// `parent` makes the dialog transient (and centred over it); it is
    /// optional so a dialog can also stand alone.
    pub fn new(parent: Option<&impl IsA<Window>>, title: &str, width: i32, height: i32) -> Self {
        let window = Window::builder()
            .title(title)
            .default_width(width.max(1))
            .default_height(height.max(1))
            .resizable(true)
            .build();
        window.add_css_class("tupai-window");
        window.add_css_class("tupai-dialog");
        // See `TupaiWindow::new`: keeps `delima-gtk-unity`'s global rules off
        // this dialog.
        window.add_css_class("delima-native");
        if let Some(parent) = parent {
            // A transient toplevel inherits its parent's application. Without
            // this GTK maps the dialog on its own `gio` application id, so the
            // compositor sees an empty `app_id` and the taskbar cannot group
            // the dialog with the window that opened it.
            if let Some(app) = parent.as_ref().application() {
                window.set_application(Some(&app));
            }
            window.set_transient_for(Some(parent.as_ref()));
            // Destroy the dialog with its owner so a closed parent never
            // leaves an orphaned transient window on screen.
            window.set_destroy_with_parent(true);
        }

        // A zero-height sentinel titlebar keeps GTK's rounded corners and
        // resize grips without drawing a second title bar.
        let sentinel = GtkBox::new(Orientation::Vertical, 0);
        sentinel.add_css_class("tupai-titlebar-sentinel");
        window.set_titlebar(Some(&sentinel));

        let header = TupaiHeaderBar::new(title, None);
        header.set_window_controls_visible(false);
        let handle: &WindowHandle = header.widget();
        handle.add_css_class("tupai-dialog-header");
        {
            // Dialogs get a single close control: minimize/maximize make no
            // sense for a transient window and only add noise.
            let close = gtk::Button::new();
            let icon = GlyphIcon::new(Glyph::Close);
            close.set_child(Some(icon.widget()));
            close.set_tooltip_text(Some("Close"));
            close.update_property(&[gtk::accessible::Property::Label("Close")]);
            close.add_css_class("tupai-close");
            close.add_css_class("tupai-dialog-close");
            let window = window.clone();
            close.connect_clicked(move |_| window.close());
            header.pack_end(&close);
        }

        let body = GtkBox::new(Orientation::Vertical, 0);
        body.add_css_class("tupai-content");
        body.add_css_class("tupai-dialog-body");
        body.set_vexpand(true);

        let actions = GtkBox::new(Orientation::Horizontal, 8);
        actions.set_halign(Align::End);
        actions.set_valign(Align::Center);

        let footer = GtkBox::new(Orientation::Horizontal, 0);
        footer.add_css_class("tupai-dialog-footer");
        footer.set_valign(Align::End);
        footer.append(&actions);

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("tupai-shell");
        root.set_vexpand(true);
        root.append(header.widget());
        root.append(&body);
        root.append(&footer);
        window.set_child(Some(&root));

        let this = Self {
            inner: std::rc::Rc::new(Inner {
                window,
                header,
                body,
                footer,
                actions,
            }),
        };
        this
    }

    /// The underlying toplevel.
    pub fn window(&self) -> &Window {
        &self.inner.window
    }

    /// The header bar, for packing extra controls.
    pub fn header(&self) -> &TupaiHeaderBar {
        &self.inner.header
    }

    /// The padded content column.
    pub fn content(&self) -> &GtkBox {
        &self.inner.body
    }

    /// The footer bar holding the action buttons.
    pub fn actions(&self) -> &GtkBox {
        &self.inner.actions
    }

    /// Appends a widget to the footer's action group (right-aligned).
    pub fn add_action(&self, widget: &impl IsA<gtk::Widget>) {
        self.inner.actions.append(widget);
    }

    /// Hides the footer entirely, for dialogs with no actions.
    ///
    /// Toggles the `tupai-dialog-no-footer` class so the body takes over the
    /// exterior bottom radii while internal seams stay square.
    pub fn set_footer_visible(&self, visible: bool) {
        self.inner.footer.set_visible(visible);
        if visible {
            self.inner
                .window
                .remove_css_class("tupai-dialog-no-footer");
        } else {
            self.inner.window.add_css_class("tupai-dialog-no-footer");
        }
    }

    /// Sets the minimum size the window can be shrunk to.
    pub fn set_min_size(&self, width: i32, height: i32) {
        self.inner
            .window
            .set_size_request(width.max(1), height.max(1));
    }

    /// Replaces the dialog title (and the window's own title).
    pub fn set_title(&self, title: &str) {
        self.inner.header.set_title(title);
        self.inner.window.set_title(Some(title));
    }

    /// Shows the dialog.
    pub fn present(&self) {
        self.inner.window.present();
    }

    /// Closes the dialog.
    pub fn close(&self) {
        self.inner.window.close();
    }
}

/// Wraps `content` in a vertically expanding scroller.
///
/// `propagate_natural_height(false)` keeps a tall page from inflating the
/// dialog's minimum height, so the window opens at its requested size and the
/// page scrolls instead of the footer being pushed off-screen.
pub fn scrolled(content: &impl IsA<gtk::Widget>) -> ScrolledWindow {
    ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .propagate_natural_height(false)
        .vexpand(true)
        .child(content)
        .build()
}

/// A caption label for dialog bodies.
pub fn caption(text: &str) -> Label {
    let label = Label::new(Some(text));
    label.add_css_class("tupai-caption");
    label.set_halign(Align::Start);
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dialog must expose its body, footer and a close control.
    #[gtk::test]
    fn dialog_has_body_footer_and_close_control() {
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Test", 400, 300);
        assert!(dialog.window().is_resizable());
        assert_eq!(dialog.window().title().as_deref(), Some("Test"));
        // The footer is present and holds the action group.
        assert!(dialog.actions().parent().is_some());
        // A close control exists in the header.
        let header = dialog.header().widget();
        assert!(header.first_child().is_some());
    }

    /// A transient dialog is destroyed with its parent instead of outliving it.
    #[gtk::test]
    fn dialog_destroys_with_its_parent() {
        let parent = gtk::Window::new();
        let dialog = TupaiDialog::new(Some(&parent), "Transient", 320, 200);
        assert!(dialog.window().must_destroy_with_parent());
        let standalone = TupaiDialog::new(None::<&gtk::Window>, "Standalone", 320, 200);
        assert!(!standalone.window().must_destroy_with_parent());
    }

    /// Actions land in the footer, not floating in the body.
    #[gtk::test]
    fn add_action_appends_to_the_footer() {
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Test", 400, 300);
        let button = gtk::Button::with_label("Close");
        dialog.add_action(&button);
        assert_eq!(dialog.actions().first_child(), Some(button.upcast()));
    }

    /// Hiding the footer removes it from the layout entirely.
    #[gtk::test]
    fn footer_can_be_hidden() {
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Test", 400, 300);
        dialog.set_footer_visible(false);
        assert!(!dialog.actions().parent().unwrap().get_visible());
    }

    /// The footer is the dialog's action bar: it must stay in the layout with
    /// the body expanding above it, so a `Close` button never floats outside
    /// the window chrome.
    #[gtk::test]
    fn footer_holds_actions_below_the_expanding_body() {
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Properties", 520, 540);
        let close = gtk::Button::with_label("Close");
        dialog.add_action(&close);
        assert!(dialog.content().vexpands(), "the body must take the slack");
        let footer = dialog.actions().parent().expect("footer exists");
        assert!(footer.get_visible(), "the footer is part of the chrome");
        assert!(
            !footer.vexpands(),
            "the footer must not compete with the body for height"
        );
        assert_eq!(dialog.actions().first_child(), Some(close.clone().upcast()));
    }

    /// The scroller must not inflate the dialog's minimum height.
    #[gtk::test]
    fn scrolled_page_does_not_propagate_natural_height() {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let scroller = scrolled(&content);
        assert!(!scroller.propagates_natural_height());
        assert!(scroller.vexpands());
    }

    #[gtk::test]
    fn footer_visibility_tracks_the_no_footer_class() {
        let dialog = TupaiDialog::new(None::<&gtk::Window>, "Test", 400, 300);
        assert!(!dialog.window().has_css_class("tupai-dialog-no-footer"));
        dialog.set_footer_visible(false);
        assert!(dialog.window().has_css_class("tupai-dialog-no-footer"));
        dialog.set_footer_visible(true);
        assert!(!dialog.window().has_css_class("tupai-dialog-no-footer"));
    }

    /// Rendered proof for both base and generated Transparent CSS: the body
    /// stays square where it meets header/footer, while the exterior 8px
    /// silhouette stays rounded and the footer stays opaque over any contrast.
    #[gtk::test]
    fn rendered_dialog_seams_are_square_with_rounded_silhouette() {
        use crate::test_support::{install_theme, settle, verify_dialog_chrome};
        use crate::theme::SurfaceMode;
        use std::time::Duration;

        if gtk::gdk::Display::default().is_none() {
            eprintln!("no display; skipping rendered dialog test");
            return;
        }
        for dark in [false, true] {
            for mode in SurfaceMode::ALL {
                install_theme(dark, mode);
                for with_footer in [true, false] {
                    let dialog = TupaiDialog::new(None::<&gtk::Window>, "Seam check", 420, 320);
                    dialog
                        .content()
                        .append(&gtk::Label::new(Some("Contrast body")));
                    if with_footer {
                        dialog.add_action(&gtk::Button::with_label("Close"));
                    }
                    dialog.set_footer_visible(with_footer);
                    dialog.present();
                    let window = dialog.window().clone();
                    verify_dialog_chrome(&dialog, dark, mode, with_footer, "default-size");

                    // Resize while mapped and re-check the same seam geometry.
                    let shell = window.child().expect("dialog shell");
                    let (before_w, before_h) = (shell.width(), shell.height());
                    window.set_default_size(620, 430);
                    assert!(
                        crate::test_support::pump_until(
                            || shell.width() != before_w || shell.height() != before_h,
                            Duration::from_secs(2),
                        ),
                        "dialog did not resize ({dark}/{mode:?}/footer={with_footer}: still {before_w}x{before_h})"
                    );
                    settle();
                    verify_dialog_chrome(&dialog, dark, mode, with_footer, "resized");
                    window.destroy();
                    settle();
                }
            }
        }
    }
}
