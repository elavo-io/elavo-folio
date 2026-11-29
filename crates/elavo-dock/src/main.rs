//! The Elavo dock. Spec: elavo-architecture-and-planning-internal,
//! planning/desktop/dock.md.

mod app_procs;
mod badges;
mod drop_focus;
mod files;
mod genie;
mod launches;
mod menus;
mod model;
mod others;
mod pins;
mod stacks;
mod trash;
mod view;

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use elavo_common::toplevels::{self, Controller, Toplevel};
use elavo_common::{AppEntry, AppIndex, ABOUT_TITLE, PANEL_APP_ID};
use elavo_dock_settings::Settings;
use gio_unix::prelude::*;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use wayland_client::backend::ObjectId;

use model::{Item, Sections};
use others::Other;
use view::{Bounce, DockView, Host, Intent, Payload, Section, Tile, TileIcon};

const APP_ID: &str = "io.elavo.Dock";
const STYLE: &str = include_str!("style.css");
/// How long an icon bounces when the application never shows a window.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(12);
const APP_PREFIX: &str = "app:";
const OTHER_PREFIX: &str = "other:";
const WINDOW_PREFIX: &str = "window:";
pub const TRASH_KEY: &str = "trash";
/// About Elavo. Shown while that window is open, then dropped. Not a recent.
pub const ABOUT_KEY: &str = "about";

pub struct Dock {
    host: Rc<HostRef>,
    app: gtk::Application,
    settings: RefCell<Settings>,
    monitors: RefCell<Vec<gio::FileMonitor>>,
    index: RefCell<AppIndex>,
    pins: RefCell<Vec<String>>,
    recents: RefCell<Vec<String>>,
    others: RefCell<Vec<Other>>,
    folders: RefCell<HashMap<String, stacks::Folder>>,
    /// In the order windows first appeared.
    toplevels: RefCell<Vec<Toplevel>>,
    last_active: RefCell<HashMap<ObjectId, u64>>,
    minimized_at: RefCell<HashMap<ObjectId, u64>>,
    counter: Cell<u64>,
    controller: Option<Controller>,
    views: RefCell<Vec<(gtk::ApplicationWindow, DockView)>>,
    sections: RefCell<Sections<ObjectId>>,
    launching: RefCell<HashMap<String, Instant>>,
    /// After a file drop, raise the first new toplevel of this desktop id.
    focus_after_drop: RefCell<HashMap<String, drop_focus::Watch<String>>>,
    /// PIDs from dock launches, kept while the app is launching or running so
    /// Force Quit can find them after the bounce ends.
    launch_pids: RefCell<HashMap<String, Vec<i32>>>,
    badges: badges::Badges,
    launches: launches::Launches,
    /// The picture of each minimized window, and its number in the
    /// compositor's directory.
    pictures: RefCell<HashMap<ObjectId, (u64, gdk::Texture)>>,
    targets_pending: Cell<Option<glib::SourceId>>,
    trash: trash::Trash,
    dragging: RefCell<Option<String>>,
    settings_window: glib::WeakRef<gtk::Window>,
}

impl Dock {
    fn new(app: &gtk::Application) -> Rc<Self> {
        let display = gdk::Display::default().expect("no display");
        // The bar uses the theme's colors. GTK loads the dark sheet only
        // when this is set, which System Settings does for itself. The dock
        // has to do it too, or it stays on the light sheet.
        follow_color_scheme();
        let css = gtk::CssProvider::new();
        css.load_from_string(STYLE);
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let (controller, events) = match toplevels::start() {
            Ok((c, rx)) => (Some(c), Some(rx)),
            Err(err) => {
                glib::g_warning!("elavo-dock", "no window list: {err}");
                (None, None)
            }
        };

        let dock = Rc::new_cyclic(|weak| Self {
            host: Rc::new(HostRef(weak.clone())),
            app: app.clone(),
            settings: RefCell::new(Settings::load()),
            monitors: RefCell::default(),
            index: RefCell::new(AppIndex::load()),
            pins: RefCell::new(pins::load()),
            recents: RefCell::new(pins::load_recents()),
            others: RefCell::new(others::load()),
            folders: RefCell::default(),
            toplevels: RefCell::default(),
            last_active: RefCell::default(),
            minimized_at: RefCell::default(),
            counter: Cell::new(0),
            controller,
            views: RefCell::default(),
            sections: RefCell::new(Sections {
                apps: Vec::new(),
                recents: Vec::new(),
                minimized: Vec::new(),
            }),
            launching: RefCell::default(),
            focus_after_drop: RefCell::default(),
            launch_pids: RefCell::default(),
            badges: badges::Badges::default(),
            launches: launches::Launches::default(),
            pictures: RefCell::default(),
            targets_pending: Cell::new(None),
            trash: trash::Trash::default(),
            dragging: RefCell::default(),
            settings_window: glib::WeakRef::new(),
        });
        dock.drop_background_recents();

        if let Some(events) = events {
            let weak = Rc::downgrade(&dock);
            glib::spawn_future_local(async move {
                while let Ok(event) = events.recv().await {
                    let Some(dock) = weak.upgrade() else {
                        break;
                    };
                    dock.on_toplevel(event);
                }
            });
        }

        let weak = Rc::downgrade(&dock);
        if let Some(monitor) = Settings::watch(move |settings| {
            if let Some(dock) = weak.upgrade() {
                dock.apply_settings(settings.clone());
            }
        }) {
            dock.monitors.borrow_mut().push(monitor);
        }

        // Lens pins and unpins through the same file.
        let weak = Rc::downgrade(&dock);
        if let Some(monitor) = elavo_common::pins::watch(move || {
            if let Some(dock) = weak.upgrade() {
                dock.reload_pins();
            }
        }) {
            dock.monitors.borrow_mut().push(monitor);
        }

        let weak = Rc::downgrade(&dock);
        let apps = elavo_common::apps::watch(move || {
            if let Some(dock) = weak.upgrade() {
                dock.index.replace(AppIndex::load());
                dock.refresh();
            }
        });
        dock.monitors.borrow_mut().extend(apps);

        let weak = Rc::downgrade(&dock);
        dock.badges.start(move || {
            if let Some(dock) = weak.upgrade() {
                dock.refresh();
            }
        });
        // Launches from Files, the desktop, Lens and anything else bounce too.
        let weak = Rc::downgrade(&dock);
        dock.launches.start(move |seen| {
            if let Some(dock) = weak.upgrade() {
                dock.launched_elsewhere(seen);
            }
        });
        let weak = Rc::downgrade(&dock);
        dock.trash.start(move || {
            if let Some(dock) = weak.upgrade() {
                dock.refresh();
            }
        });
        dock.load_folders();

        let weak = Rc::downgrade(&dock);
        display.monitors().connect_items_changed(move |_, _, _, _| {
            if let Some(dock) = weak.upgrade() {
                dock.rebuild_views();
            }
        });
        let weak = Rc::downgrade(&dock);
        gtk::IconTheme::for_display(&display).connect_changed(move |_| {
            if let Some(dock) = weak.upgrade() {
                dock.rebuild_views();
            }
        });
        dock.rebuild_views();
        dock
    }

    fn weak_host(&self) -> Weak<dyn Host> {
        let weak: Weak<HostRef> = Rc::downgrade(&self.host);
        weak
    }

    fn next(&self) -> u64 {
        let n = self.counter.get() + 1;
        self.counter.set(n);
        n
    }

    fn on_toplevel(self: &Rc<Self>, event: toplevels::Event) {
        match event {
            toplevels::Event::Changed(toplevel) => {
                glib::g_debug!(
                    "elavo-dock",
                    "window app_id={:?} title={:?} activated={} minimized={} -> {:?}",
                    toplevel.app_id,
                    toplevel.title,
                    toplevel.activated,
                    toplevel.minimized,
                    self.index
                        .borrow()
                        .match_app_id(&toplevel.app_id)
                        .map(|e| e.id.clone()),
                );
                let mut list = self.toplevels.borrow_mut();
                let (was_active, was_minimized, is_new) =
                    match list.iter_mut().find(|t| t.key == toplevel.key) {
                        Some(existing) => {
                            let was = (existing.activated, existing.minimized);
                            *existing = toplevel.clone();
                            (was.0, was.1, false)
                        }
                        None => {
                            // A new window may belong to an application
                            // installed after the dock started.
                            if self.index.borrow().match_app_id(&toplevel.app_id).is_none() {
                                self.index.replace(AppIndex::load());
                            }
                            list.push(toplevel.clone());
                            if toplevel.app_id != PANEL_APP_ID
                                && !model::background_service(&toplevel.app_id)
                            {
                                self.touch_recent(&toplevel.app_id);
                            }
                            (false, false, true)
                        }
                    };
                drop(list);
                if toplevel.activated && !was_active {
                    let n = self.next();
                    self.last_active
                        .borrow_mut()
                        .insert(toplevel.key.clone(), n);
                }
                if toplevel.minimized && !was_minimized {
                    let n = self.next();
                    self.minimized_at
                        .borrow_mut()
                        .insert(toplevel.key.clone(), n);
                    self.load_picture(&toplevel, true);
                } else if !toplevel.minimized {
                    self.minimized_at.borrow_mut().remove(&toplevel.key);
                    self.pictures.borrow_mut().remove(&toplevel.key);
                }
                if is_new {
                    self.maybe_focus_after_drop(&toplevel);
                }
            }
            toplevels::Event::Closed(key) => {
                let id = {
                    let list = self.toplevels.borrow();
                    let index = self.index.borrow();
                    list.iter()
                        .find(|t| t.key == key)
                        .and_then(|t| index.match_app_id(&t.app_id).map(|e| e.id.clone()))
                };
                self.toplevels.borrow_mut().retain(|t| t.key != key);
                self.last_active.borrow_mut().remove(&key);
                self.minimized_at.borrow_mut().remove(&key);
                self.pictures.borrow_mut().remove(&key);
                if let Some(id) = id.filter(|id| !self.has_window(id)) {
                    self.launches.note_window_closed(&id);
                }
            }
        }
        self.refresh();
    }

    /// Drop a blacklisted service left in the recents file by an older dock.
    fn drop_background_recents(&self) {
        let mut recents = self.recents.borrow_mut();
        let before = recents.len();
        recents.retain(|id| !model::background_service(id));
        if recents.len() != before {
            pins::save_recents(&recents);
        }
    }

    fn touch_recent(&self, app_id: &str) {
        if model::background_service(app_id) {
            return;
        }
        let Some(id) = self
            .index
            .borrow()
            .match_app_id(app_id)
            .filter(|entry| !model::background_service(&entry.id))
            .map(|e| e.id.clone())
        else {
            return;
        };
        let mut recents = self.recents.borrow_mut();
        if recents.first() != Some(&id) {
            model::touch_recent(&mut recents, &id, pins::MAX_RECENTS * 4);
            pins::save_recents(&recents);
        }
    }

    fn apply_settings(self: &Rc<Self>, settings: Settings) {
        let old = self.settings.replace(settings.clone());
        if old.display != settings.display {
            self.rebuild_views();
            return;
        }
        for (_, view) in self.views.borrow().iter() {
            view.set_settings(&settings);
        }
        self.refresh();
    }

    fn compute(&self) -> Sections<ObjectId> {
        let index = self.index.borrow();
        let toplevels = self.toplevels.borrow();
        let settings = self.settings.borrow();
        let minimized_at = self.minimized_at.borrow();
        let windows: Vec<model::Window<ObjectId>> = toplevels
            .iter()
            .filter(|t| t.app_id != PANEL_APP_ID)
            .map(|t| model::Window {
                key: t.key.clone(),
                app_id: &t.app_id,
                activated: t.activated,
                minimized: t.minimized,
            })
            .collect();
        // A NoDisplay application's dialog, such as the Applications
        // service asking Uninstall or Keep, is not an application to reopen.
        let recents: Vec<String> = self
            .recents
            .borrow()
            .iter()
            .filter(|id| index.get(id).is_some_and(|e| e.shown))
            .cloned()
            .collect();
        let mut sections = model::sections(
            &self.pins.borrow(),
            &recents,
            |id| index.get(id).is_some(),
            &windows,
            |app_id| {
                index
                    .match_app_id(app_id)
                    .filter(|e| e.shown)
                    .map(|e| e.id.clone())
            },
            &model::Options {
                recents: settings.show_recents,
                max_recents: pins::MAX_RECENTS,
                minimized_tiles: !settings.minimize_to_application,
            },
        );
        sections
            .minimized
            .sort_by_key(|k| minimized_at.get(k).copied().unwrap_or(0));
        // An application launched from elsewhere that has no icon yet gets
        // one while it bounces, where its running icon will appear.
        let launching_now = self.launching.borrow();
        let mut launching: Vec<(&String, &Instant)> = launching_now
            .iter()
            .filter(|(_, at)| at.elapsed() < LAUNCH_TIMEOUT)
            .collect();
        launching.sort_by_key(|(_, at)| **at);
        for (id, _) in launching {
            let present = sections
                .apps
                .iter()
                .chain(&sections.recents)
                .any(|i| i.desktop_id.as_deref() == Some(id.as_str()));
            if present || !index.get(id).is_some_and(|e| e.shown) {
                continue;
            }
            let item = Item {
                desktop_id: Some(id.clone()),
                app_id: None,
                pinned: false,
                recent: settings.show_recents,
                windows: Vec::new(),
                focused: false,
            };
            if settings.show_recents {
                sections.recents.insert(0, item);
            } else {
                sections.apps.push(item);
            }
        }
        sections
    }

    /// Recompute what the dock shows and hand it to every view.
    fn refresh(self: &Rc<Self>) {
        let sections = self.compute();
        {
            let mut launching = self.launching.borrow_mut();
            let running: Vec<&str> = sections
                .apps
                .iter()
                .chain(&sections.recents)
                .filter(|i| i.running())
                .filter_map(|i| i.desktop_id.as_deref())
                .collect();
            launching
                .retain(|id, at| !running.contains(&id.as_str()) && at.elapsed() < LAUNCH_TIMEOUT);
            drop_focus::expire(&mut self.focus_after_drop.borrow_mut(), Instant::now());
            let keep: Vec<String> = running
                .iter()
                .copied()
                .map(str::to_owned)
                .chain(launching.keys().cloned())
                .collect();
            self.launch_pids
                .borrow_mut()
                .retain(|id, _| keep.iter().any(|k| k == id));
        }
        self.sections.replace(sections);
        let tiles = self.tiles();
        for (_, view) in self.views.borrow().iter() {
            view.set_tiles(tiles.clone());
        }
        self.schedule_targets();
    }

    /// The compositor snapshots a window as it minimizes, before the dock
    /// hears. Pick that picture up; once more shortly if it is not there.
    fn load_picture(self: &Rc<Self>, toplevel: &Toplevel, retry: bool) {
        let taken: Vec<u64> = self.pictures.borrow().values().map(|(n, _)| *n).collect();
        let found = genie::find_picture(&toplevel.app_id, &toplevel.title, &taken)
            .and_then(|p| gdk::Texture::from_filename(&p.png).ok().map(|t| (p.n, t)));
        match found {
            Some(picture) => {
                self.pictures
                    .borrow_mut()
                    .insert(toplevel.key.clone(), picture);
            }
            None if retry => {
                let weak = Rc::downgrade(self);
                let key = toplevel.key.clone();
                glib::timeout_add_local_once(Duration::from_millis(200), move || {
                    let Some(dock) = weak.upgrade() else {
                        return;
                    };
                    let toplevel = dock
                        .toplevels
                        .borrow()
                        .iter()
                        .find(|t| t.key == key && t.minimized)
                        .cloned();
                    if let Some(toplevel) = toplevel {
                        dock.load_picture(&toplevel, false);
                        dock.refresh();
                    }
                });
            }
            None => {}
        }
    }

    /// Write where icons rest once the tiles have settled.
    fn schedule_targets(self: &Rc<Self>) {
        if let Some(id) = self.targets_pending.take() {
            id.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(350), move || {
            if let Some(dock) = weak.upgrade() {
                dock.targets_pending.set(None);
                dock.write_targets();
            }
        });
        self.targets_pending.set(Some(id));
    }

    fn write_targets(&self) {
        let animate = gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations());
        let mut targets = genie::Targets::new(animate);
        let sections = self.sections.borrow();
        let toplevels = self.toplevels.borrow();
        for (window, view) in self.views.borrow().iter() {
            use gtk4_layer_shell::LayerShell;
            let Some(output) = window.monitor().and_then(|m| m.connector()) else {
                continue;
            };
            let (icons, slot) = view.resting_icons();
            let rect_of = |key: &str| icons.iter().find(|(k, _)| k == key).map(|(_, r)| *r);
            if let Some(slot) = slot {
                targets.slot(&output, &slot);
            }
            for item in sections.apps.iter().chain(&sections.recents) {
                let Some(r) = rect_of(&app_key(item)) else {
                    continue;
                };
                let mut ids: Vec<&str> = item
                    .windows
                    .iter()
                    .filter_map(|k| toplevels.iter().find(|t| &t.key == k))
                    .map(|t| t.app_id.as_str())
                    .collect();
                ids.extend(item.app_id.as_deref());
                ids.sort_unstable();
                ids.dedup();
                for id in ids {
                    targets.app(&output, id, &r);
                }
            }
            for key in &sections.minimized {
                let Some(t) = toplevels.iter().find(|t| &t.key == key) else {
                    continue;
                };
                if let Some(r) = rect_of(&window_key(key)) {
                    targets.window(&output, &t.app_id, &t.title, &r);
                }
            }
        }
        targets.write();
    }

    fn tiles(&self) -> Vec<Tile> {
        let sections = self.sections.borrow();
        let settings = self.settings.borrow();
        let mut tiles: Vec<Tile> = Vec::new();
        for item in &sections.apps {
            tiles.push(self.app_tile(item, Section::Apps, &settings));
        }
        if !sections.recents.is_empty() {
            tiles.push(Tile::divider(0));
            for item in &sections.recents {
                tiles.push(self.app_tile(item, Section::Recents, &settings));
            }
        }
        if let Some(about) = self.about_tile(&settings) {
            tiles.push(about);
        }
        tiles.push(Tile::divider(1));
        let folders = self.folders.borrow();
        for other in self.others.borrow().iter() {
            let Some(folder) = folders.get(&other.uri) else {
                continue;
            };
            let icon = if folder.is_dir
                && other.display == others::Display::Stack
                && !folder.preview.is_empty()
            {
                TileIcon::Stack(folder.preview.clone())
            } else {
                TileIcon::Icon(folder.icon.clone())
            };
            tiles.push(Tile {
                key: format!("{OTHER_PREFIX}{}", other.uri),
                section: Section::Others,
                icon: Some(icon),
                label: folder.name.clone(),
                indicator: false,
                badge: None,
                progress: None,
                bounce: Bounce::None,
                draggable: true,
            });
        }
        let toplevels = self.toplevels.borrow();
        for key in &sections.minimized {
            let Some(window) = toplevels.iter().find(|t| &t.key == key) else {
                continue;
            };
            let index = self.index.borrow();
            let entry = index.match_app_id(&window.app_id);
            tiles.push(Tile {
                key: window_key(key),
                section: Section::Windows,
                icon: Some(TileIcon::Window(
                    app_icon(entry, Some(&window.app_id)),
                    self.pictures.borrow().get(key).map(|(_, t)| t.clone()),
                )),
                label: if window.title.is_empty() {
                    entry.map(|e| e.name.clone()).unwrap_or_default()
                } else {
                    window.title.clone()
                },
                indicator: false,
                badge: None,
                progress: None,
                bounce: Bounce::None,
                draggable: false,
            });
        }
        let full = self.trash.full();
        tiles.push(Tile {
            key: TRASH_KEY.to_owned(),
            section: Section::Trash,
            icon: Some(TileIcon::Icon(
                gio::ThemedIcon::from_names(if full {
                    &["user-trash-full", "user-trash"]
                } else {
                    &["user-trash"]
                })
                .upcast(),
            )),
            label: "Trash".to_owned(),
            indicator: false,
            badge: None,
            progress: None,
            bounce: Bounce::None,
            draggable: false,
        });
        tiles
    }

    fn about_window(&self) -> Option<Toplevel> {
        self.toplevels
            .borrow()
            .iter()
            .find(|t| t.app_id == PANEL_APP_ID && t.title == ABOUT_TITLE)
            .cloned()
    }

    fn about_tile(&self, settings: &Settings) -> Option<Tile> {
        self.about_window()?;
        Some(Tile {
            key: ABOUT_KEY.to_owned(),
            section: Section::Apps,
            icon: Some(TileIcon::Icon(gio::ThemedIcon::new(PANEL_APP_ID).upcast())),
            label: "About Elavo".to_owned(),
            indicator: settings.show_indicators,
            badge: None,
            progress: None,
            bounce: Bounce::None,
            draggable: false,
        })
    }

    fn app_tile(&self, item: &Item<ObjectId>, section: Section, settings: &Settings) -> Tile {
        let entry = self.entry(item);
        let launching = item
            .desktop_id
            .as_ref()
            .is_some_and(|id| self.launching.borrow().contains_key(id));
        let badge = item
            .desktop_id
            .as_deref()
            .and_then(|id| self.badges.get(id));
        let urgent = badge.as_ref().is_some_and(|b| b.urgent) && !item.focused;
        Tile {
            key: app_key(item),
            section,
            icon: Some(TileIcon::Icon(app_icon(
                entry.as_ref(),
                item.app_id.as_deref(),
            ))),
            label: entry
                .as_ref()
                .map(|e| e.name.clone())
                .or_else(|| item.app_id.clone())
                .unwrap_or_default(),
            indicator: settings.show_indicators && (item.running() || launching),
            badge: badge.as_ref().and_then(|b| b.count_label()),
            progress: badge.as_ref().and_then(|b| b.progress),
            bounce: if launching {
                Bounce::Launch
            } else if urgent {
                Bounce::Attention
            } else {
                Bounce::None
            },
            draggable: item
                .desktop_id
                .as_deref()
                .is_some_and(|id| id != pins::FILES),
        }
    }

    fn rebuild_views(self: &Rc<Self>) {
        for (window, _) in self.views.take() {
            window.destroy();
        }
        let display = gdk::Display::default().expect("no display");
        let monitors: Vec<gdk::Monitor> = (0..display.monitors().n_items())
            .filter_map(|i| display.monitors().item(i).and_downcast::<gdk::Monitor>())
            .collect();
        let settings = self.settings.borrow().clone();
        let chosen: Vec<&gdk::Monitor> = match &settings.display {
            Some(connector) => monitors
                .iter()
                .filter(|m| m.connector().as_deref() == Some(connector.as_str()))
                .collect(),
            None => Vec::new(),
        };
        let targets: Vec<&gdk::Monitor> = if chosen.is_empty() {
            monitors.iter().collect()
        } else {
            chosen
        };
        let views: Vec<_> = targets
            .into_iter()
            .map(|monitor| DockView::window(&self.app, monitor, self.weak_host(), &settings))
            .collect();
        self.views.replace(views);
        self.refresh();
    }

    fn load_folders(self: &Rc<Self>) {
        let others = self.others.borrow().clone();
        let mut folders = self.folders.borrow_mut();
        folders.retain(|uri, _| others.iter().any(|o| &o.uri == uri));
        for other in &others {
            let weak = Rc::downgrade(self);
            let uri = other.uri.clone();
            let folder = stacks::Folder::load(other, move || {
                if let Some(dock) = weak.upgrade() {
                    dock.reload_folder(&uri);
                }
            });
            folders.insert(other.uri.clone(), folder);
        }
    }

    fn reload_folder(self: &Rc<Self>, uri: &str) {
        let Some(other) = self.others.borrow().iter().find(|o| o.uri == uri).cloned() else {
            return;
        };
        if let Some(folder) = self.folders.borrow_mut().get_mut(uri) {
            folder.refresh(&other);
        }
        self.refresh();
    }

    fn entry(&self, item: &Item<ObjectId>) -> Option<AppEntry> {
        item.desktop_id
            .as_deref()
            .and_then(|id| self.index.borrow().get(id).cloned())
    }

    pub fn item(&self, key: &str) -> Option<Item<ObjectId>> {
        let sections = self.sections.borrow();
        sections
            .apps
            .iter()
            .chain(&sections.recents)
            .find(|i| app_key(i) == key)
            .cloned()
    }

    fn has_windows(&self, desktop_id: &str) -> bool {
        let sections = self.sections.borrow();
        sections
            .apps
            .iter()
            .chain(&sections.recents)
            .any(|i| i.desktop_id.as_deref() == Some(desktop_id) && i.running())
    }

    pub fn other(&self, key: &str) -> Option<Other> {
        let uri = key.strip_prefix(OTHER_PREFIX)?;
        self.others.borrow().iter().find(|o| o.uri == uri).cloned()
    }

    pub fn is_folder(&self, uri: &str) -> bool {
        self.folders.borrow().get(uri).is_some_and(|f| f.is_dir)
    }

    pub fn window(&self, key: &str) -> Option<Toplevel> {
        let id = key.strip_prefix(WINDOW_PREFIX)?;
        self.toplevels
            .borrow()
            .iter()
            .find(|t| t.key.protocol_id().to_string() == id)
            .cloned()
    }

    /// Windows of an application, least recently used first.
    pub fn windows_of(&self, item: &Item<ObjectId>) -> Vec<Toplevel> {
        let last_active = self.last_active.borrow();
        let mut windows: Vec<Toplevel> = self
            .toplevels
            .borrow()
            .iter()
            .filter(|t| item.windows.contains(&t.key))
            .cloned()
            .collect();
        windows.sort_by_key(|t| last_active.get(&t.key).copied().unwrap_or(0));
        windows
    }

    pub fn controller(&self) -> Option<&Controller> {
        self.controller.as_ref()
    }

    /// As on a Mac: an application that is not running launches. One that
    /// is brings all its windows forward, the most recently used on top. If
    /// every window is minimized, the most recent one comes back.
    fn activate_app(self: &Rc<Self>, item: &Item<ObjectId>) {
        if self.windows_of(item).is_empty() {
            self.launch(item, None);
            return;
        }
        self.raise_app(item);
    }

    /// Raise the application's windows; most recently used ends up focused.
    fn raise_app(&self, item: &Item<ObjectId>) {
        let windows = self.windows_of(item);
        let Some(controller) = self.controller.as_ref().filter(|_| !windows.is_empty()) else {
            return;
        };
        let visible: Vec<&Toplevel> = windows.iter().filter(|t| !t.minimized).collect();
        if visible.is_empty() {
            let restore = windows
                .iter()
                .max_by_key(|t| self.minimized_at.borrow().get(&t.key).copied().unwrap_or(0));
            if let Some(window) = restore {
                controller.activate(window);
            }
            return;
        }
        for window in visible {
            controller.activate(window);
        }
    }

    /// Focus a toplevel that appeared after a file drop onto its application.
    fn maybe_focus_after_drop(&self, toplevel: &Toplevel) {
        let Some(id) = self
            .index
            .borrow()
            .match_app_id(&toplevel.app_id)
            .map(|e| e.id.clone())
        else {
            return;
        };
        let key = window_key(&toplevel.key);
        let focus = {
            let mut pending = self.focus_after_drop.borrow_mut();
            drop_focus::take_new_to_focus(&mut pending, &id, &key, Instant::now())
        };
        if focus {
            if let Some(controller) = self.controller() {
                controller.activate(toplevel);
            }
        }
    }

    /// A launch the dock heard about on the session bus. Bounce the icon as
    /// for a launch from the dock, when the application has no window yet.
    fn launched_elsewhere(self: &Rc<Self>, seen: launches::Seen) {
        let (id, bus_name) = match seen {
            launches::Seen::DesktopFile(path) if path.is_absolute() => {
                (self.desktop_id_for(&gio::File::for_path(&path)), None)
            }
            launches::Seen::DesktopFile(path) => {
                let id = path.to_string_lossy().into_owned();
                (self.index.borrow().get(&id).map(|e| e.id.clone()), None)
            }
            // Only an application GLib starts over D-Bus; another program
            // taking a name that matches a desktop file is not a launch.
            launches::Seen::BusName(name) => {
                let id = self
                    .index
                    .borrow()
                    .get(&format!("{name}.desktop"))
                    .filter(|e| e.info.boolean("DBusActivatable"))
                    .map(|e| e.id.clone());
                (id, Some(name))
            }
        };
        let Some(id) = id else {
            return;
        };
        let shown = self.index.borrow().get(&id).is_some_and(|e| e.shown);
        if !shown
            || !pins::waits_for_a_window(&id)
            || model::background_service(&id)
            || self.launching.borrow().contains_key(&id)
            || self.has_window(&id)
            || !self.launches.should_bounce(&id, bus_name.as_deref())
        {
            return;
        }
        glib::g_debug!("elavo-dock", "launch seen on the bus: {id}");
        self.launching.borrow_mut().insert(id, Instant::now());
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(LAUNCH_TIMEOUT, move || {
            if let Some(dock) = weak.upgrade() {
                dock.refresh();
            }
        });
        self.refresh();
    }

    fn has_window(&self, id: &str) -> bool {
        let index = self.index.borrow();
        self.toplevels
            .borrow()
            .iter()
            .any(|t| index.match_app_id(&t.app_id).is_some_and(|e| e.id == id))
    }

    pub fn is_launching(&self, id: &str) -> bool {
        self.launching.borrow().contains_key(id)
    }

    pub fn launch(self: &Rc<Self>, item: &Item<ObjectId>, action: Option<&str>) {
        let Some(entry) = self.entry(item) else {
            return;
        };
        let track = action.is_none() && !item.running() && pins::waits_for_a_window(&entry.id);
        if track && self.launching.borrow().contains_key(&entry.id) {
            return;
        }
        let pids = elavo_common::launch_with_pids(&entry.info, action);
        if !pids.is_empty() {
            self.launch_pids.borrow_mut().insert(entry.id.clone(), pids);
        }
        if track {
            self.launching
                .borrow_mut()
                .insert(entry.id.clone(), Instant::now());
            let weak = Rc::downgrade(self);
            glib::timeout_add_local_once(LAUNCH_TIMEOUT, move || {
                if let Some(dock) = weak.upgrade() {
                    dock.refresh();
                }
            });
            self.refresh();
        }
    }

    /// Open `files` with the application, tracking PIDs for bounce and Force Quit.
    /// Raises a running app immediately; watches for a new toplevel so the
    /// window that handles the drop (or a cold-started window) becomes active.
    /// GdkAppLaunchContext supplies an XDG activation token on launch.
    pub fn open_files(self: &Rc<Self>, item: &Item<ObjectId>, files: &[gio::File]) {
        let Some(entry) = self.entry(item) else {
            return;
        };
        let track = !item.running() && pins::waits_for_a_window(&entry.id);
        if track && self.launching.borrow().contains_key(&entry.id) {
            return;
        }
        let existing: HashSet<String> = self
            .windows_of(item)
            .iter()
            .map(|t| window_key(&t.key))
            .collect();
        if item.running() {
            self.raise_app(item);
        }
        self.focus_after_drop.borrow_mut().insert(
            entry.id.clone(),
            drop_focus::Watch::new(existing, Instant::now()),
        );
        let pids = elavo_common::launch_files_with_pids(&entry.info, files);
        if !pids.is_empty() {
            self.launch_pids
                .borrow_mut()
                .entry(entry.id.clone())
                .or_default()
                .extend(pids);
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(drop_focus::TIMEOUT, move || {
            if let Some(dock) = weak.upgrade() {
                drop_focus::expire(&mut dock.focus_after_drop.borrow_mut(), Instant::now());
                dock.refresh();
            }
        });
        if track {
            self.launching
                .borrow_mut()
                .insert(entry.id.clone(), Instant::now());
            let weak = Rc::downgrade(self);
            glib::timeout_add_local_once(LAUNCH_TIMEOUT, move || {
                if let Some(dock) = weak.upgrade() {
                    dock.refresh();
                }
            });
        }
        self.refresh();
    }

    /// SIGKILL the application's process tree and clear any launch bounce.
    /// Processes are found from PIDs recorded at launch, `.eapp` bundles, and
    /// the systemd app units named after the desktop id, so apps the dock did
    /// not start (Flatpaks especially) are killed too. Only when none are
    /// found does it fall back to asking the windows to close.
    pub fn force_quit(self: &Rc<Self>, item: &Item<ObjectId>) {
        let entry = self.entry(item);
        let mut pids = Vec::new();
        let app_id = item
            .desktop_id
            .as_deref()
            .map(|id| id.strip_suffix(".desktop").unwrap_or(id).to_owned());
        if let Some(id) = item.desktop_id.as_deref() {
            self.launching.borrow_mut().remove(id);
            self.focus_after_drop.borrow_mut().remove(id);
            if let Some(recorded) = self.launch_pids.borrow_mut().remove(id) {
                pids.extend(recorded);
            }
        }
        if let Some(entry) = entry.as_ref() {
            pids.extend(bundle_pids(&entry.info));
        }
        if let Some(app_id) = app_id.as_deref() {
            pids.extend(app_procs::scan(app_id));
        }
        let own = std::process::id() as i32;
        let uid = unsafe { libc::getuid() };
        pids.retain(|&pid| pid > 1 && pid != own && owned_by(pid, uid));
        pids.sort_unstable();
        pids.dedup();
        let flatpak = app_id.as_deref().filter(|id| {
            entry.as_ref().is_some_and(|e| e.info.has_key("X-Flatpak")) || is_flatpak(id)
        });
        if let Some(id) = flatpak {
            // Non-blocking; the cgroup kill below covers a failure here.
            let _ = std::process::Command::new("flatpak")
                .args(["kill", id])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
        let found = !pids.is_empty();
        for pid in pids {
            kill_tree(pid, own, uid);
        }
        if !found && flatpak.is_none() {
            eprintln!(
                "elavo-dock: Force Quit found no processes for {}; asking its windows to close",
                app_id.as_deref().unwrap_or("unknown app")
            );
            if let Some(controller) = self.controller() {
                for window in self.windows_of(item) {
                    controller.close(&window);
                }
            }
        }
        self.refresh();
    }

    /// Super+N: the Nth application, pins first.
    fn activate_slot(self: &Rc<Self>, slot: usize) {
        let item = {
            let sections = self.sections.borrow();
            sections
                .apps
                .iter()
                .chain(&sections.recents)
                .nth(slot)
                .cloned()
        };
        if let Some(item) = item {
            self.activate_app(&item);
        }
    }

    pub fn set_pinned(self: &Rc<Self>, id: &str, pinned: bool) {
        {
            let mut pins = self.pins.borrow_mut();
            if !pins::set_pin(&mut pins, id, pinned) {
                return;
            }
            pins::save(&pins);
        }
        self.refresh();
    }

    /// Take up pins saved by someone else, such as Lens. The Dock's own
    /// saves come back here too and change nothing.
    fn reload_pins(self: &Rc<Self>) {
        let Some(mut saved) = elavo_common::pins::read_saved() else {
            return;
        };
        pins::lock_files(&mut saved);
        if *self.pins.borrow() == saved {
            return;
        }
        self.pins.replace(saved);
        self.refresh();
    }

    pub fn forget_recent(self: &Rc<Self>, id: &str) {
        {
            let mut recents = self.recents.borrow_mut();
            recents.retain(|r| r != id);
            pins::save_recents(&recents);
        }
        self.refresh();
    }

    /// Pin `ids` before visible application slot `slot`.
    fn pin_at(self: &Rc<Self>, ids: &[String], slot: usize, exclude: Option<&str>) {
        {
            let mut pins = self.pins.borrow_mut();
            let visible: Vec<String> = self
                .sections
                .borrow()
                .apps
                .iter()
                .filter(|i| i.pinned)
                .filter_map(|i| i.desktop_id.clone())
                .filter(|id| Some(id.as_str()) != exclude)
                .collect();
            let mut to = pins::after_files(model::pin_index(&pins, &visible, slot));
            for id in ids {
                if id == pins::FILES {
                    continue;
                }
                model::place_pin(&mut pins, id, to);
                to = pins.iter().position(|p| p == id).map_or(to, |at| at + 1);
            }
            pins::lock_files(&mut pins);
            pins::save(&pins);
        }
        self.refresh();
    }

    pub fn update_other(self: &Rc<Self>, uri: &str, f: impl FnOnce(&mut Other)) {
        {
            let mut items = self.others.borrow_mut();
            let Some(item) = items.iter_mut().find(|o| o.uri == uri) else {
                return;
            };
            f(item);
            others::save(&items);
        }
        self.reload_folder(uri);
    }

    pub fn remove_other(self: &Rc<Self>, uri: &str) {
        {
            let mut items = self.others.borrow_mut();
            items.retain(|o| o.uri != uri);
            others::save(&items);
        }
        self.load_folders();
        self.refresh();
    }

    fn place_others(self: &Rc<Self>, uris: &[String], slot: usize) {
        {
            let mut items = self.others.borrow_mut();
            let mut slot = slot;
            for uri in uris {
                let existing = items.iter().position(|o| &o.uri == uri);
                let item = match existing {
                    Some(from) => {
                        if from < slot {
                            slot -= 1;
                        }
                        items.remove(from)
                    }
                    None => Other::new(uri.clone()),
                };
                let at = slot.min(items.len());
                items.insert(at, item);
                slot += 1;
            }
            others::save(&items);
        }
        self.load_folders();
        self.refresh();
    }

    /// System Settings' Desktop & Dock pane when it is installed, or the
    /// dock's own settings window.
    pub fn open_settings(&self) {
        if gio_unix::DesktopAppInfo::new("io.elavo.SystemSettings.desktop").is_some() {
            let argv = ["elavo-system-settings", "--pane", "dock"].map(std::ffi::OsStr::new);
            match gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE) {
                Ok(_) => return,
                Err(err) => glib::g_warning!("elavo-dock", "opening System Settings: {err}"),
            }
        }
        if let Some(window) = self.settings_window.upgrade() {
            window.present();
            return;
        }
        let window = elavo_dock_settings::window(&self.app);
        self.settings_window.set(Some(&window));
        window.present();
    }

    fn desktop_id_for(&self, file: &gio::File) -> Option<String> {
        let path = file.path()?;
        let desktop = if path.extension().is_some_and(|e| e == "eapp") {
            path.join("launch.desktop")
        } else if path.extension().is_some_and(|e| e == "desktop") {
            path.clone()
        } else {
            return None;
        };
        let index = self.index.borrow();
        if let Some(entry) = index
            .shown()
            .find(|e| e.info.filename().as_deref() == Some(desktop.as_path()))
        {
            return Some(entry.id.clone());
        }
        let info = gio_unix::DesktopAppInfo::from_filename(&desktop)?;
        let elavo_id = info.string("X-Elavo-Id").map(|s| format!("{s}.desktop"));
        let basename = desktop.file_name()?.to_string_lossy().into_owned();
        [elavo_id, Some(basename)]
            .into_iter()
            .flatten()
            .find(|id| index.get(id).is_some())
    }
}

pub fn app_key(item: &Item<ObjectId>) -> String {
    format!("{APP_PREFIX}{}", item.key())
}

fn window_key(key: &ObjectId) -> String {
    format!("{WINDOW_PREFIX}{}", key.protocol_id())
}

fn app_icon(entry: Option<&AppEntry>, app_id: Option<&str>) -> gio::Icon {
    let theme = gdk::Display::default().map(|d| gtk::IconTheme::for_display(&d));
    if let Some(entry) = entry {
        if let Some(icon) = entry.icon() {
            if icon_is_usable(&icon, theme.as_ref()) {
                return icon;
            }
        }
        if let Some(icon) = bundle_standard_icon(entry) {
            return icon;
        }
    }
    // Not a fallback list: GTK tries every name in the current theme before
    // the next one, so Adwaita's generic icon would beat an application's
    // own icon in hicolor.
    let name = app_id
        .filter(|id| theme.as_ref().is_some_and(|t| t.has_icon(id)))
        .unwrap_or("application-x-executable");
    gio::ThemedIcon::new(name).upcast()
}

/// True for a file icon whose path exists, or a themed icon the theme knows.
fn icon_is_usable(icon: &gio::Icon, theme: Option<&gtk::IconTheme>) -> bool {
    if let Some(file) = icon.downcast_ref::<gio::FileIcon>() {
        return file.file().path().is_some_and(|p| p.is_file());
    }
    if let Ok(themed) = icon.clone().downcast::<gio::ThemedIcon>() {
        let Some(theme) = theme else {
            return true;
        };
        return themed.names().iter().any(|n| theme.has_icon(n));
    }
    true
}

/// `standard-icon.png` next to a bundle's launch.desktop, when Elavo wrote one.
fn bundle_standard_icon(entry: &AppEntry) -> Option<gio::Icon> {
    let dir = bundle_dir(entry)?;
    let path = dir.join("standard-icon.png");
    path.is_file()
        .then(|| gio::FileIcon::new(&gio::File::for_path(path)).upcast())
}

fn bundle_dir(entry: &AppEntry) -> Option<PathBuf> {
    if let Some(bundle) = entry.info.string("X-Elavo-Bundle") {
        return Some(PathBuf::from(bundle.as_str()));
    }
    let path = entry.info.filename()?;
    let parent = path.parent()?;
    parent
        .extension()
        .is_some_and(|e| e == "eapp")
        .then(|| parent.to_path_buf())
}

/// What the views hold: a weak handle, so a view never keeps the dock alive.
struct HostRef(Weak<Dock>);

impl HostRef {
    fn rc(&self) -> Option<Rc<Dock>> {
        self.0.upgrade()
    }
}

impl Host for HostRef {
    fn activate(&self, view: &DockView, key: &str) {
        let Some(dock) = self.rc() else {
            return;
        };
        if key == ABOUT_KEY {
            let window = dock.about_window();
            if let Some(window) = window {
                if let Some(controller) = dock.controller() {
                    controller.activate(&window);
                }
            }
        } else if let Some(item) = dock.item(key) {
            dock.activate_app(&item);
        } else if let Some(other) = dock.other(key) {
            if dock.is_folder(&other.uri) {
                stacks::show(&dock, view, key, &other);
            } else {
                files::open_uri(&other.uri);
            }
        } else if let Some(window) = dock.window(key) {
            if let Some(controller) = dock.controller() {
                controller.activate(&window);
            }
        } else if key == TRASH_KEY {
            files::open_uri("trash:///");
        }
    }

    fn menu(&self, view: &DockView, key: &str) {
        if let Some(dock) = self.rc() {
            menus::show(&dock, view, key);
        }
    }

    fn drag_begin(&self, key: &str) {
        if let Some(dock) = self.rc() {
            dock.dragging.replace(Some(key.to_owned()));
        }
    }

    fn drag_removed(&self, key: &str) {
        let Some(dock) = self.rc() else {
            return;
        };
        if let Some(item) = dock.item(key) {
            let Some(id) = item.desktop_id.as_deref() else {
                return;
            };
            if item.pinned && id != pins::FILES {
                dock.set_pinned(id, false);
            } else if item.recent && !item.running() {
                dock.forget_recent(id);
            }
        } else if let Some(other) = dock.other(key) {
            dock.remove_other(&other.uri);
        }
    }

    fn drag_end(&self) {
        if let Some(dock) = self.rc() {
            dock.dragging.replace(None);
            dock.refresh();
        }
    }

    fn dragging(&self) -> Option<String> {
        self.rc().and_then(|dock| dock.dragging.borrow().clone())
    }

    fn classify(&self, files: &[gio::File]) -> Payload {
        let Some(dock) = self.rc().filter(|_| !files.is_empty()) else {
            return Payload::Files(Vec::new());
        };
        let ids: Vec<String> = files
            .iter()
            .filter_map(|f| dock.desktop_id_for(f))
            .collect();
        if ids.len() == files.len() {
            Payload::Apps(ids, files.to_vec())
        } else {
            Payload::Files(files.to_vec())
        }
    }

    fn can_open(&self, key: &str, files: &[gio::File]) -> bool {
        let Some(dock) = self.rc().filter(|_| !files.is_empty()) else {
            return false;
        };
        if let Some(other) = dock.other(key) {
            // A folder takes files that are not already in it and are not
            // the folder or one of its parents.
            let folder = gio::File::for_uri(&other.uri);
            return dock.is_folder(&other.uri)
                && files.iter().all(|f| {
                    !f.equal(&folder)
                        && !folder.has_prefix(f)
                        && f.parent().is_none_or(|p| !p.equal(&folder))
                });
        }
        let Some(entry) = dock.item(key).and_then(|i| dock.entry(&i)) else {
            return false;
        };
        files::app_opens(&entry.info, files)
    }

    fn opens_mime(&self, key: &str, files: &[gio::File]) -> bool {
        let Some(dock) = self.rc().filter(|_| !files.is_empty()) else {
            return false;
        };
        let Some(entry) = dock.item(key).and_then(|i| dock.entry(&i)) else {
            return false;
        };
        files::app_opens_mime(&entry.info, files)
    }

    fn accept_drop(&self, intent: Intent, payload: Payload) -> bool {
        let Some(dock) = self.rc() else {
            return false;
        };
        match (intent, payload) {
            (Intent::MoveApp { key, slot }, Payload::Internal) => {
                let Some(id) = dock.item(&key).and_then(|i| i.desktop_id) else {
                    return false;
                };
                dock.pin_at(std::slice::from_ref(&id), slot, Some(&id));
                true
            }
            (Intent::MoveOther { key, slot }, Payload::Internal) => {
                let Some(other) = dock.other(&key) else {
                    return false;
                };
                dock.place_others(&[other.uri], slot);
                true
            }
            (Intent::Pin { slot }, Payload::Apps(ids, _)) => {
                dock.pin_at(&ids, slot, None);
                true
            }
            // An application that is open cannot be deleted; the
            // Applications service says why.
            (Intent::Trash, Payload::Apps(ids, files)) => {
                if let Some(open) = ids.iter().find(|id| dock.has_windows(id)) {
                    let name = dock
                        .index
                        .borrow()
                        .get(open)
                        .map(|e| e.name.clone())
                        .unwrap_or_else(|| open.trim_end_matches(".desktop").to_owned());
                    files::tell_open(&name);
                    return false;
                }
                files::trash(files);
                true
            }
            (Intent::AddOther { slot }, Payload::Files(files)) => {
                let uris: Vec<String> = files.iter().map(|f| f.uri().to_string()).collect();
                dock.place_others(&uris, slot);
                true
            }
            (Intent::OpenWith(key), Payload::Files(files)) => {
                let Some(item) = dock.item(&key) else {
                    return false;
                };
                dock.open_files(&item, &files);
                true
            }
            (Intent::IntoFolder(key), Payload::Files(files)) => {
                let Some(other) = dock.other(&key) else {
                    return false;
                };
                files::move_into(files, gio::File::for_uri(&other.uri));
                true
            }
            (Intent::Trash, Payload::Files(files)) => {
                files::trash(files);
                true
            }
            _ => false,
        }
    }

    fn resize(&self, size: i32) {
        Settings::update(|s| s.icon_size = size);
    }
}

struct Options {
    activate: Option<usize>,
    settings: bool,
}

fn parse_args(args: &[std::ffi::OsString]) -> Options {
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let value = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse::<i64>().ok())
    };
    Options {
        activate: value("--activate").and_then(|n| usize::try_from(n - 1).ok()),
        settings: args.iter().any(|a| a == "--settings"),
    }
}

/// `org.gnome.desktop.interface` `color-scheme`. Anything else is light,
/// including an empty value and `prefer-light`.
fn scheme_is_dark(value: &str) -> bool {
    value == "prefer-dark"
}

/// Load the dark theme sheet while the color scheme is dark, and switch
/// when it changes. The settings object is kept so the signal stays connected.
fn follow_color_scheme() {
    let Some(source) = gio::SettingsSchemaSource::default() else {
        return;
    };
    let Some(schema) = source.lookup("org.gnome.desktop.interface", true) else {
        return;
    };
    if !schema.has_key("color-scheme") {
        return;
    }
    let desktop = gio::Settings::new("org.gnome.desktop.interface");
    let apply = {
        let desktop = desktop.clone();
        move || {
            let Some(settings) = gtk::Settings::default() else {
                return;
            };
            set_gtk_dark(
                &settings,
                scheme_is_dark(desktop.string("color-scheme").as_str()),
            );
        }
    };
    apply();
    desktop.connect_changed(Some("color-scheme"), move |_, _| apply());
    thread_local! {
        static HELD: RefCell<Option<gio::Settings>> = const { RefCell::new(None) };
    }
    HELD.with(|slot| slot.replace(Some(desktop)));
}

/// PIDs whose executable or command line sits inside `info`'s `.eapp` bundle.
/// Plain desktop files are not matched by path here: shared interpreters would
/// make that unsafe. Those rely on PIDs recorded at launch and on the systemd
/// app units found by `app_procs::scan`.
fn bundle_pids(info: &gio_unix::DesktopAppInfo) -> Vec<i32> {
    let Some(bundle) = info.filename().and_then(|path| {
        path.parent()
            .filter(|p| p.extension().is_some_and(|e| e == "eapp"))
            .and_then(|p| std::fs::canonicalize(p).ok())
    }) else {
        return Vec::new();
    };
    let Ok(proc) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for entry in proc.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let proc_path = entry.path();
        let under = std::fs::read_link(proc_path.join("exe"))
            .ok()
            .is_some_and(|exe| exe.starts_with(&bundle));
        // Only argv[0]: a shell or editor that merely names the bundle in
        // its arguments must not be killed.
        let mentioned = std::fs::read(proc_path.join("cmdline"))
            .ok()
            .and_then(|cmd| cmd.split(|b| *b == 0).next().map(|a| a.to_vec()))
            .is_some_and(|argv0| {
                std::path::Path::new(&*String::from_utf8_lossy(&argv0)).starts_with(&bundle)
            });
        if under || mentioned {
            pids.push(pid);
        }
    }
    pids
}

fn children_of(pid: i32) -> Vec<i32> {
    let Ok(proc) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let needle = format!("{pid}");
    proc.flatten()
        .filter_map(|entry| {
            let child = entry.file_name().to_string_lossy().parse::<i32>().ok()?;
            let ppid = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            // /proc/pid/stat: pid (comm) state ppid ...
            let close = ppid.rfind(')')?;
            let mut fields = ppid[close + 1..].split_whitespace();
            let _state = fields.next()?;
            let parent = fields.next()?;
            (parent == needle).then_some(child)
        })
        .collect()
}

/// Whether `/proc/<pid>` belongs to `uid`.
fn owned_by(pid: i32, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == uid)
}

/// Whether `id` is an installed Flatpak app.
fn is_flatpak(id: &str) -> bool {
    std::process::Command::new("flatpak")
        .args(["list", "--app", "--columns=application"])
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|l| l.trim() == id)
        })
}

/// SIGKILL `pid` and its descendants, skipping PID 1, the dock itself, and
/// anything not owned by `uid`.
fn kill_tree(pid: i32, own: i32, uid: u32) {
    if pid <= 1 || pid == own || !owned_by(pid, uid) {
        return;
    }
    for child in children_of(pid) {
        kill_tree(child, own, uid);
    }
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
}

fn main() -> glib::ExitCode {
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    let dock: Rc<OnceCell<Rc<Dock>>> = Rc::default();
    app.connect_command_line(move |app, cmdline| {
        let options = parse_args(&cmdline.arguments());
        let dock = dock.get_or_init(|| {
            std::mem::forget(app.hold());
            Dock::new(app)
        });
        if let Some(slot) = options.activate {
            dock.activate_slot(slot);
        }
        if options.settings {
            dock.open_settings();
        }
        glib::ExitCode::SUCCESS
    });
    app.run()
}

/// Load the light or dark sheet for `dark`. GTK 4.24 picks the sheet from
/// `gtk-interface-color-scheme`, and `gtk-application-prefer-dark-theme`
/// reloads the sheet before it updates that value, so one call alone loads
/// the sheet of the previous scheme. Set the scheme first where GTK has it,
/// then set the old property twice so the reload sees the new scheme. The
/// theme name is left alone so accent changes still reach the app.
fn set_gtk_dark(settings: &gtk::Settings, dark: bool) {
    let scheme = settings
        .find_property("gtk-interface-color-scheme")
        .and_then(|pspec| {
            let class = gtk::glib::EnumClass::with_type(pspec.value_type())?;
            class.to_value_by_nick(if dark { "dark" } else { "light" })
        });
    if let Some(value) = &scheme {
        settings.set_property_from_value("gtk-interface-color-scheme", value);
    }
    settings.set_gtk_application_prefer_dark_theme(dark);
    settings.set_gtk_application_prefer_dark_theme(dark);
}

#[cfg(test)]
mod tests {
    use super::scheme_is_dark;

    #[test]
    fn only_prefer_dark_selects_the_dark_sheet() {
        assert!(scheme_is_dark("prefer-dark"));
        assert!(!scheme_is_dark("prefer-light"));
        assert!(!scheme_is_dark("default"));
        assert!(!scheme_is_dark(""));
    }
}
