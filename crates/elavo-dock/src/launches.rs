//! Launches the dock did not start, so their icons bounce too.
//!
//! GLib announces every launch it spawns from a desktop file with
//! `org.gtk.gio.DesktopAppInfo.Launched` on the session bus. Files, the
//! desktop, Lens, the panel, Applications and `gio launch` all go through it.
//! An application GLib starts over D-Bus (`DBusActivatable=true`) gets no
//! such signal; it takes its bus name instead, which `NameOwnerChanged`
//! reports.
//!
//! A DBusActivatable app can drop its name when its last window closes, then
//! be started again as a service with no window. That is not a launch: the
//! dock ignores a launch seen shortly after the last window closed, and a
//! well-known name that was just released and taken again.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::{gio, glib};

/// After a last window closes, or a well-known name is released, this long
/// a launch seen on the bus is treated as a leftover, not a new launch.
pub const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Where a launch was seen.
pub enum Seen {
    /// The desktop file GLib launched (a path, or a bare desktop ID).
    DesktopFile(PathBuf),
    /// A well-known bus name that just got its first owner.
    BusName(String),
}

/// Recent window closes and bus-name releases, so a leftover activation
/// does not bounce the icon.
#[derive(Default)]
pub struct Guard {
    last_window_closed: HashMap<String, Instant>,
    /// When a well-known name last went from an owner to none.
    released_at: HashMap<String, Instant>,
}

impl Guard {
    pub fn note_window_closed(&mut self, id: &str, at: Instant) {
        self.last_window_closed.insert(id.to_owned(), at);
    }

    /// Follow a well-known name's `NameOwnerChanged` old and new owners.
    pub fn note_name(&mut self, name: &str, old: &str, new: &str, at: Instant) {
        if name.starts_with(':') {
            return;
        }
        if !old.is_empty() && new.is_empty() {
            self.released_at.insert(name.to_owned(), at);
        }
    }

    fn recent(map: &HashMap<String, Instant>, key: &str, now: Instant) -> bool {
        map.get(key)
            .is_some_and(|at| now.saturating_duration_since(*at) < CLOSE_GRACE)
    }

    /// Whether this launch should bounce. `bus_name` is set for a
    /// `NameOwnerChanged` first owner, and is the well-known name.
    pub fn should_bounce(&self, id: &str, bus_name: Option<&str>, now: Instant) -> bool {
        if Self::recent(&self.last_window_closed, id, now) {
            return false;
        }
        if let Some(name) = bus_name {
            if Self::recent(&self.released_at, name, now) {
                return false;
            }
        }
        true
    }
}

#[derive(Default)]
pub struct Launches {
    subscriptions: Rc<RefCell<Vec<(gio::DBusConnection, gio::SignalSubscriptionId)>>>,
    guard: Rc<RefCell<Guard>>,
}

/// The desktop file in a `Launched` signal's parameters, `(aysxasa{sv})`.
pub fn launched_desktop_file(params: &glib::Variant) -> Option<PathBuf> {
    let file = params.try_child_value(0)?;
    let bytes: Vec<u8> = file.get()?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes).to_vec();
    if bytes.is_empty() {
        return None;
    }
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

/// A well-known name and its old and new owners from `NameOwnerChanged`.
pub fn name_owners(params: &glib::Variant) -> Option<(String, String, String)> {
    let (name, old, new) = params.get::<(String, String, String)>()?;
    (!name.starts_with(':')).then_some((name, old, new))
}

/// The name in a `NameOwnerChanged` that went from no owner to one, unless
/// it is a unique name.
pub fn new_owner(params: &glib::Variant) -> Option<String> {
    let (name, old, new) = name_owners(params)?;
    (old.is_empty() && !new.is_empty()).then_some(name)
}

impl Launches {
    pub fn note_window_closed(&self, id: &str) {
        self.guard
            .borrow_mut()
            .note_window_closed(id, Instant::now());
    }

    pub fn should_bounce(&self, id: &str, bus_name: Option<&str>) -> bool {
        self.guard
            .borrow()
            .should_bounce(id, bus_name, Instant::now())
    }

    pub fn start(&self, seen: impl Fn(Seen) + 'static) {
        let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
            return;
        };
        let seen = Rc::new(seen);
        let mut subscriptions = self.subscriptions.borrow_mut();
        let on_launch = seen.clone();
        #[allow(deprecated)]
        let id = bus.signal_subscribe(
            None,
            Some("org.gtk.gio.DesktopAppInfo"),
            Some("Launched"),
            Some("/org/gtk/gio/DesktopAppInfo"),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, params| {
                if let Some(path) = launched_desktop_file(params) {
                    on_launch(Seen::DesktopFile(path));
                }
            },
        );
        subscriptions.push((bus.clone(), id));
        let guard = self.guard.clone();
        #[allow(deprecated)]
        let id = bus.signal_subscribe(
            Some("org.freedesktop.DBus"),
            Some("org.freedesktop.DBus"),
            Some("NameOwnerChanged"),
            Some("/org/freedesktop/DBus"),
            None,
            gio::DBusSignalFlags::NONE,
            move |_, _, _, _, _, params| {
                if let Some((name, old, new)) = name_owners(params) {
                    guard
                        .borrow_mut()
                        .note_name(&name, &old, &new, Instant::now());
                }
                if let Some(name) = new_owner(params) {
                    seen(Seen::BusName(name));
                }
            },
        );
        subscriptions.push((bus, id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::*;

    const FILES: &str = "io.elavo.Files.desktop";
    const FILES_BUS: &str = "io.elavo.Files";

    #[test]
    fn reads_the_desktop_file_from_launched() {
        let uris: Vec<String> = Vec::new();
        let extras = glib::VariantDict::new(None);
        let params = glib::Variant::tuple_from_iter([
            glib::Variant::array_from_fixed_array(
                b"/usr/share/applications/io.elavo.Music.desktop\0",
            ),
            "".to_variant(),
            42i64.to_variant(),
            uris.to_variant(),
            extras.end(),
        ]);
        assert_eq!(
            launched_desktop_file(&params),
            Some(PathBuf::from(
                "/usr/share/applications/io.elavo.Music.desktop"
            ))
        );
    }

    #[test]
    fn only_a_first_owner_of_a_well_known_name_counts() {
        let v = |a: &str, b: &str, c: &str| (a, b, c).to_variant();
        assert_eq!(
            new_owner(&v("org.gnome.TextEditor", "", ":1.9")).as_deref(),
            Some("org.gnome.TextEditor")
        );
        assert_eq!(new_owner(&v("org.gnome.TextEditor", ":1.9", "")), None);
        assert_eq!(new_owner(&v(":1.9", "", ":1.9")), None);
    }

    #[test]
    fn a_launch_right_after_the_last_window_closes_does_not_bounce() {
        let mut guard = Guard::default();
        let t0 = Instant::now();
        guard.note_window_closed(FILES, t0);
        assert!(
            !guard.should_bounce(FILES, None, t0 + Duration::from_millis(200)),
            "a launch seen just after the last window closed is a leftover"
        );
        assert!(
            !guard.should_bounce(FILES, Some(FILES_BUS), t0 + Duration::from_secs(1)),
            "a bus name taken just after the last window closed is a leftover"
        );
        assert!(
            guard.should_bounce(FILES, None, t0 + CLOSE_GRACE),
            "a later launch, after the grace, still bounces"
        );
    }

    #[test]
    fn a_bus_name_released_then_reacquired_does_not_bounce() {
        let mut guard = Guard::default();
        let t0 = Instant::now();
        guard.note_name(FILES_BUS, ":1.9", "", t0);
        assert!(
            !guard.should_bounce(FILES, Some(FILES_BUS), t0 + Duration::from_millis(200)),
            "taking the name again right after releasing it is a service restart"
        );
        assert!(
            guard.should_bounce(FILES, Some(FILES_BUS), t0 + CLOSE_GRACE),
            "taking the name again after the grace is a new launch"
        );
    }

    #[test]
    fn a_first_bus_name_owner_still_bounces() {
        let guard = Guard::default();
        let now = Instant::now();
        assert!(
            guard.should_bounce(FILES, Some(FILES_BUS), now),
            "a first owner, with no recent window or name, is a launch"
        );
        assert!(
            guard.should_bounce(FILES, None, now),
            "a desktop-file launch with no recent window is a launch"
        );
    }
}
