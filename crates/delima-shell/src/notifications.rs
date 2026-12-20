//! Notification model and feed widget.
//!
//! The store hands out [`WeakNotificationStore`] handles to listeners so a
//! subscription can never keep the store (and its widget tree) alive.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{Align, Box as GtkBox, Image, Label, Orientation};

use delima_system::notifications::Urgency;

use crate::shell_ui::icon_button;

/// A single notification in the feed.
#[derive(Clone)]
pub struct Notification {
    pub id: u64,
    pub title: String,
    pub body: String,
    pub app: String,
    /// The D-Bus id this notification was delivered under, when it came from
    /// the bus. Actions and signals are keyed by it.
    pub dbus_id: Option<u32>,
    /// `(action key, label)` pairs rendered as buttons.
    pub actions: Vec<(String, String)>,
    /// Themed icon name, or empty for the default.
    pub icon: String,
    /// File the notification refers to, if any.
    pub file: Option<String>,
    /// Urgency the sender asked for, routine when it named none.
    pub urgency: Urgency,
}

struct StoreInner {
    items: RefCell<Vec<Notification>>,
    next_id: Cell<u64>,
    listeners: RefCell<Vec<Box<dyn Fn()>>>,
}

/// Shared, ordered notification feed.
#[derive(Clone)]
pub struct NotificationStore {
    inner: Rc<StoreInner>,
}

/// Non-owning store handle for listeners.
#[derive(Clone)]
pub struct WeakNotificationStore(Weak<StoreInner>);

impl Default for NotificationStore {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationStore {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(StoreInner {
                items: RefCell::new(Vec::new()),
                next_id: Cell::new(1),
                listeners: RefCell::new(Vec::new()),
            }),
        }
    }

    pub fn downgrade(&self) -> WeakNotificationStore {
        WeakNotificationStore(Rc::downgrade(&self.inner))
    }

    pub fn push(&self, title: &str, body: &str, app: &str) -> Notification {
        self.push_detailed(crate::notifications::Notification {
            id: 0,
            title: title.to_string(),
            body: body.to_string(),
            app: app.to_string(),
            dbus_id: None,
            actions: Vec::new(),
            icon: String::new(),
            file: None,
            urgency: Urgency::Normal,
        })
    }

    /// Inserts a fully described notification, assigning it a local id.
    ///
    /// A notification with a `dbus_id` that is already present replaces it, so
    /// a client updating a progress notification does not stack duplicates.
    pub fn push_detailed(&self, mut item: Notification) -> Notification {
        let mut items = self.inner.items.borrow_mut();
        if let Some(dbus_id) = item.dbus_id
            && let Some(index) = items
                .iter()
                .position(|existing| existing.dbus_id == Some(dbus_id))
        {
            // Keep the local id so widgets keyed by it stay stable.
            item.id = items[index].id;
            items.remove(index);
            items.insert(0, item.clone());
            drop(items);
            self.notify();
            return item;
        }
        item.id = self.inner.next_id.replace(self.inner.next_id.get() + 1);
        items.insert(0, item.clone());
        drop(items);
        self.notify();
        item
    }

    /// Removes the notification carrying `dbus_id`, if present.
    pub fn dismiss_dbus(&self, dbus_id: u32) -> Option<Notification> {
        let mut items = self.inner.items.borrow_mut();
        let index = items
            .iter()
            .position(|item| item.dbus_id == Some(dbus_id))?;
        let removed = items.remove(index);
        drop(items);
        self.notify();
        Some(removed)
    }

    /// The notification carrying `dbus_id`.
    pub fn find_dbus(&self, dbus_id: u32) -> Option<Notification> {
        self.inner
            .items
            .borrow()
            .iter()
            .find(|item| item.dbus_id == Some(dbus_id))
            .cloned()
    }

    pub fn dismiss(&self, id: u64) {
        self.inner.items.borrow_mut().retain(|item| item.id != id);
        self.notify();
    }

    pub fn clear(&self) {
        self.inner.items.borrow_mut().clear();
        self.notify();
    }

    pub fn len(&self) -> usize {
        self.inner.items.borrow().len()
    }

    pub fn snapshot(&self) -> Vec<Notification> {
        self.inner.items.borrow().clone()
    }

    pub fn connect_changed(&self, listener: impl Fn() + 'static) {
        self.inner.listeners.borrow_mut().push(Box::new(listener));
    }

    fn notify(&self) {
        for listener in self.inner.listeners.borrow().iter() {
            listener();
        }
    }
}

impl WeakNotificationStore {
    pub fn upgrade(&self) -> Option<NotificationStore> {
        self.0.upgrade().map(|inner| NotificationStore { inner })
    }

    /// Number of notifications the store still holds (0 if dropped).
    pub fn len(&self) -> usize {
        self.0
            .upgrade()
            .map(|inner| inner.items.borrow().len())
            .unwrap_or(0)
    }
}

/// Notification feed widget (live list + empty state, hosted by `SidePanel`).
pub struct NotificationsPane {
    root: GtkBox,
}

/// Callback a notification row fires for an action button.
type ActionCallback = Rc<dyn Fn(u32, &str)>;
/// Callback fired when the user dismisses a row.
///
/// Dismissing must reach the owning client as `NotificationClosed`, so the
/// panel does not remove the entry silently.
type DismissCallback = Rc<dyn Fn(u32)>;

impl NotificationsPane {
    /// Builds a scrollable notification feed (used inside `SidePanel`,
    /// which supplies its own DND + Clear All header).
    /// Builds the feed with an action and a dismissal callback.
    ///
    /// `on_action` receives `(dbus_id, action_key)` so the shell can emit
    /// `ActionInvoked` and carry out the action; `on_dismiss` receives the id
    /// so a dismissal reaches the owning client as `NotificationClosed`.
    pub fn with_callbacks(
        store: &NotificationStore,
        on_action: impl Fn(u32, &str) + 'static,
        on_dismiss: impl Fn(u32) + 'static,
    ) -> Self {
        let root = GtkBox::new(Orientation::Vertical, 10);

        // Centered empty state: muted bell + message.
        let empty_box = GtkBox::new(Orientation::Vertical, 8);
        empty_box.set_halign(Align::Center);
        empty_box.set_valign(Align::Center);
        empty_box.set_vexpand(true);
        empty_box.add_css_class("tupai-empty-state");
        let bell = Image::from_icon_name("preferences-system-notifications-symbolic");
        bell.set_pixel_size(40);
        bell.add_css_class("tupai-empty-bell");
        let empty = Label::new(Some("All caught up"));
        empty.add_css_class("tupai-empty-title");
        let empty_hint = Label::new(Some("Notifications you receive will show up here."));
        empty_hint.add_css_class("tupai-caption");
        empty_box.append(&bell);
        empty_box.append(&empty);
        empty_box.append(&empty_hint);

        let list = GtkBox::new(Orientation::Vertical, 8);
        let content = GtkBox::new(Orientation::Vertical, 0);
        content.set_vexpand(true);
        content.append(&empty_box);
        content.append(&list);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .vexpand(true)
            .child(&content)
            .build();

        root.append(&scroller);

        let on_action: ActionCallback = Rc::new(on_action);
        let on_dismiss: DismissCallback = Rc::new(on_dismiss);
        // Initial render + live refresh (weak store: no ownership cycle).
        let weak = store.downgrade();
        rebuild(
            &store.snapshot(),
            &list,
            &empty_box,
            &weak,
            &on_action,
            &on_dismiss,
        );
        let listener_list = list.clone();
        let listener_empty = empty_box.clone();
        let listener_store = weak.clone();
        let listener_action = on_action.clone();
        let listener_dismiss = on_dismiss.clone();
        store.connect_changed(move || {
            let items = listener_store
                .upgrade()
                .map(|store| store.snapshot())
                .unwrap_or_default();
            rebuild(
                &items,
                &listener_list,
                &listener_empty,
                &listener_store,
                &listener_action,
                &listener_dismiss,
            );
        });

        Self { root }
    }

    pub fn widget(&self) -> &GtkBox {
        &self.root
    }
}

fn rebuild(
    items: &[Notification],
    list: &GtkBox,
    empty: &GtkBox,
    store: &WeakNotificationStore,
    on_action: &ActionCallback,
    on_dismiss: &DismissCallback,
) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
    empty.set_visible(items.is_empty());

    for item in items {
        list.append(&notification_row(item, store, on_action, on_dismiss));
    }
}

fn notification_row(
    item: &Notification,
    store: &WeakNotificationStore,
    on_action: &ActionCallback,
    on_dismiss: &DismissCallback,
) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    row.add_css_class("tupai-notification");

    let icon_name = if item.icon.is_empty() {
        "dialog-information-symbolic"
    } else {
        item.icon.as_str()
    };
    let icon = Image::from_icon_name(icon_name);
    icon.set_pixel_size(16);
    icon.set_size_request(18, 18);
    icon.set_margin_top(2);
    icon.set_valign(Align::Start);
    icon.add_css_class("tupai-dim");

    let text = GtkBox::new(Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.set_halign(Align::Fill);

    // Each line scrolls inside the space between the two fixed icon slots.
    let title = crate::side_panel::MarqueeLabel::new(&item.title, Some("tupai-card-title"));
    let body = crate::side_panel::MarqueeLabel::new(&item.body, Some("tupai-dim"));
    let app = crate::side_panel::MarqueeLabel::new(&item.app, Some("tupai-caption"));

    text.append(title.widget());
    text.append(body.widget());
    if !item.actions.is_empty() {
        let buttons = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .min_children_per_line(1)
            .column_spacing(6)
            .row_spacing(4)
            .build();
        buttons.add_css_class("tupai-notification-actions");
        for (key, label) in &item.actions {
            let caption = Label::new(Some(label));
            caption.set_ellipsize(gtk::pango::EllipsizeMode::End);
            caption.set_max_width_chars(18);
            let button = gtk::Button::new();
            button.set_child(Some(&caption));
            button.set_tooltip_text(Some(label));
            button.add_css_class("tupai-notification-action");
            let key = key.clone();
            let on_action = on_action.clone();
            let dbus_id = item.dbus_id;
            button.connect_clicked(move |_| {
                if let Some(dbus_id) = dbus_id {
                    on_action(dbus_id, &key);
                }
            });
            buttons.append(&button);
        }
        text.append(&buttons);
    }
    text.append(app.widget());

    let dismiss = icon_button("window-close-symbolic", "Dismiss");
    dismiss.add_css_class("tupai-flat");
    dismiss.add_css_class("tupai-notification-close");
    if let Some(image) = dismiss.child().and_downcast::<Image>() {
        image.set_pixel_size(16);
    }
    dismiss.set_valign(Align::Start);
    {
        let store = store.clone();
        let on_dismiss = on_dismiss.clone();
        let id = item.id;
        let dbus_id = item.dbus_id;
        dismiss.connect_clicked(move |_| {
            // Tell the sender first, so it can drop its own copy, then remove
            // the row locally.
            if let Some(dbus_id) = dbus_id {
                on_dismiss(dbus_id);
            }
            if let Some(store) = store.upgrade() {
                store.dismiss(id);
            }
        });
    }

    row.append(&icon);
    row.append(&text);
    row.append(&dismiss);
    row.set_hexpand(false);
    row.set_halign(Align::Fill);
    // The feed rebuilds rows from scratch on every change; stop the marquee
    // timers as the old row is torn down instead of letting them tick on a
    // detached widget.
    row.connect_destroy(move |_| {
        title.dispose();
        body.dispose();
        app.dispose();
    });
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    fn long_notification_scrolls_between_icon_and_dismiss_button() {
        let _gtk = crate::gtk_test_lock::lock();
        let store = NotificationStore::new();
        let long = "notification".repeat(40);
        let mut item = store.push(&long, &long, &long);
        item.icon = "applications-games".into();
        item.actions = vec![("open".into(), long); 6];
        let action: ActionCallback = Rc::new(|_, _| {});
        let dismiss: DismissCallback = Rc::new(|_| {});
        let row = notification_row(&item, &store.downgrade(), &action, &dismiss);

        let width = crate::side_panel::SIDE_PANEL_WIDTH - 52 - 16;
        assert!(row.measure(Orientation::Horizontal, -1).0 <= width);
        let height = row.measure(Orientation::Vertical, width).1;
        row.allocate(width, height, -1, None);

        let icon = row.first_child().and_downcast::<Image>().unwrap();
        let text = icon.next_sibling().unwrap();
        let close = row.last_child().unwrap();
        let title = text
            .first_child()
            .and_downcast::<gtk::ScrolledWindow>()
            .unwrap();
        assert_eq!(icon.pixel_size(), 16);
        let leading = icon.compute_bounds(&row).unwrap();
        let column = text.compute_bounds(&row).unwrap();
        let trailing = close.compute_bounds(&row).unwrap();
        assert!(leading.x() + leading.width() < column.x());
        assert!(column.x() + column.width() < trailing.x());
        let scroll = title.hadjustment();
        assert!(scroll.page_size() > 0.0 && scroll.upper() > scroll.page_size());
    }
}
