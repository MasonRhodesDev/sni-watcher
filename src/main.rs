//! A standalone `org.kde.StatusNotifierWatcher` daemon.
//!
//! Why this exists: when a status bar (e.g. Waybar) hosts the watcher in-process,
//! anything that kills or freezes the bar — `hyprctl reload` does both — takes the
//! tray registry down with it. Bars recover by restarting, which rebuilds an empty
//! registry; well-behaved apps re-register, but Electron apps (Slack, Discord, ...)
//! register exactly once and never come back until relaunched.
//!
//! Hosting the watcher in this separate, headless, Wayland-less process decouples the
//! registry from the bar's lifecycle: the bar can be restarted freely and just
//! re-attaches as a host, reading the still-intact registry. Nothing has to re-register.
//!
//! Spec: https://www.freedesktop.org/wiki/Specifications/StatusNotifierItem/StatusNotifierWatcher/

use std::convert::Infallible;
use std::sync::Mutex;

use anyhow::{Context, Result};
use futures_util::StreamExt;
use std::path::PathBuf;
use tokio::signal::unix::{signal, SignalKind};
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::names::WellKnownName;
use zbus::object_server::SignalEmitter;

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const DEFAULT_ITEM_PATH: &str = "/StatusNotifierItem";

/// A single registration: the advertised `service+path` string that hosts consume,
/// plus the unique bus name we watch for disappearance so we can clean it up.
#[derive(Clone)]
struct Registration {
    /// e.g. `:1.234/StatusNotifierItem` or `org.kde.StatusNotifierItem-42-1/StatusNotifierItem`
    entry: String,
    /// unique bus name of the registering connection (`:1.234`)
    owner: String,
}

impl Registration {
    /// Resolve a `RegisterStatusNotifierItem` argument into a registration.
    /// `service` is an object path (the item lives on the sender's connection),
    /// a bus name (the item lives at the well-known path), or `busname/path`
    /// (current Chromium, and so Slack since its 2026-09 Electron: e.g.
    /// `org.freedesktop.StatusNotifierItem-947574-1/StatusNotifierItem/1`).
    fn for_item(service: &str, sender: &str) -> Registration {
        let (advertised_service, path) = if service.starts_with('/') {
            // sender's connection hosts the item at the given path
            (sender.to_string(), service.to_string())
        } else if let Some(slash) = service.find('/') {
            // bus name and object path in one string; keep both as given
            (service[..slash].to_string(), service[slash..].to_string())
        } else {
            // `service` is a bus name; item lives at the well-known path
            (service.to_string(), DEFAULT_ITEM_PATH.to_string())
        };

        let entry = format!("{advertised_service}{path}");
        let owner = if sender.is_empty() {
            advertised_service
        } else {
            sender.to_string()
        };
        Registration { entry, owner }
    }
}

#[derive(Default)]
struct Watcher {
    items: Mutex<Vec<Registration>>,
    hosts: Mutex<Vec<Registration>>,
    /// Where the item registry is mirrored on disk (`$XDG_RUNTIME_DIR/sni-watcher/items`).
    /// `None` disables persistence.
    state_path: Option<PathBuf>,
}

/// One item per line: `entry<TAB>owner`. Blank and malformed lines are skipped.
fn parse_state(text: &str) -> Vec<Registration> {
    text.lines()
        .filter_map(|line| {
            let (entry, owner) = line.split_once('\t')?;
            if entry.is_empty() || owner.is_empty() {
                return None;
            }
            Some(Registration {
                entry: entry.to_string(),
                owner: owner.to_string(),
            })
        })
        .collect()
}

fn render_state(items: &[Registration]) -> String {
    let mut out = String::new();
    for r in items {
        out.push_str(&r.entry);
        out.push('\t');
        out.push_str(&r.owner);
        out.push('\n');
    }
    out
}

/// `$XDG_RUNTIME_DIR/sni-watcher/items`, or `None` when the runtime dir is unset.
fn default_state_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(dir).join("sni-watcher").join("items"))
}

impl Watcher {
    fn with_state(state_path: Option<PathBuf>, items: Vec<Registration>) -> Self {
        Watcher {
            items: Mutex::new(items),
            hosts: Mutex::new(Vec::new()),
            state_path,
        }
    }

    /// Mirror the item registry to disk so a restart (crash, upgrade, reload)
    /// comes back with the same list. Atomic: write a sibling, then rename.
    /// Failures are logged, never fatal: the in-memory registry is the truth.
    fn persist(&self) {
        let Some(path) = &self.state_path else { return };
        let text = render_state(&self.items.lock().unwrap());
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, text)?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(err) = result {
            tracing::warn!(%err, path = %path.display(), "could not persist the item registry");
        }
    }

    /// Track an item registration. Returns `false` (and changes nothing) when
    /// the exact entry is already registered.
    fn add_item(&self, registration: Registration) -> bool {
        let mut items = self.items.lock().unwrap();
        if items.iter().any(|r| r.entry == registration.entry) {
            return false;
        }
        items.push(registration);
        true
    }

    /// Track a host registration. Returns `false` when already registered.
    fn add_host(&self, registration: Registration) -> bool {
        let mut hosts = self.hosts.lock().unwrap();
        if hosts.iter().any(|r| r.entry == registration.entry) {
            return false;
        }
        hosts.push(registration);
        true
    }

    /// Drop every registration owned by a bus name that just vanished.
    /// Returns the removed item entries and whether the last host just left.
    fn evict_owner(&self, gone: &str) -> (Vec<String>, bool) {
        let mut removed_items = Vec::new();
        {
            let mut items = self.items.lock().unwrap();
            items.retain(|r| {
                if r.owner == gone {
                    removed_items.push(r.entry.clone());
                    false
                } else {
                    true
                }
            });
        }

        let host_now_empty = {
            let mut hosts = self.hosts.lock().unwrap();
            let had_hosts = !hosts.is_empty();
            hosts.retain(|r| r.owner != gone);
            had_hosts && hosts.is_empty()
        };

        (removed_items, host_now_empty)
    }
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    /// An item (or its menu) asks to be tracked. `service` is either a bus name
    /// (item lives at the default path) or an object path (item lives on the sender).
    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let registration = Registration::for_item(service, &sender);
        let entry = registration.entry.clone();

        if !self.add_item(registration) {
            tracing::debug!(%entry, "item already registered, ignoring");
            return;
        }

        tracing::info!(%entry, "item registered");
        self.persist();
        let _ = Self::status_notifier_item_registered(&emitter, &entry).await;
    }

    /// A host (the bar) announces itself. Items often wait for a host before showing.
    async fn register_status_notifier_host(
        &self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let owner = if sender.is_empty() {
            service.to_string()
        } else {
            sender
        };

        if !self.add_host(Registration {
            entry: service.to_string(),
            owner,
        }) {
            return;
        }

        tracing::info!(host = %service, "host registered");
        let _ = Self::status_notifier_host_registered(&emitter).await;
    }

    #[zbus(property)]
    async fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.entry.clone())
            .collect()
    }

    /// Always `true`. The only host here is the bar, and the bar restarts
    /// (hyprctl reload, config reloads, crashes), leaving no host for a few
    /// hundred milliseconds each time. Chromium, and so every Electron app,
    /// reads this property exactly once when it creates its tray icon and gives
    /// up for the lifetime of the process on `false`. Slack did exactly that at
    /// login on 2026-09-28: its tray init landed inside a 224 ms Waybar restart
    /// window and the icon never appeared. A watcher whose purpose is to outlive
    /// the bar answers for the bar: a host will be here. Items registered while
    /// no bar runs are shown as soon as one attaches; nothing is lost.
    #[zbus(property)]
    async fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    async fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_unregistered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Drop every registration owned by a bus name that just vanished, emitting the
/// appropriate unregistration signals. This is what keeps the registry honest when
/// an app actually exits (as opposed to the bar merely restarting).
async fn handle_name_lost(
    iface_ref: &zbus::object_server::InterfaceRef<Watcher>,
    gone: &str,
) -> zbus::Result<()> {
    let (removed_items, host_now_empty) = iface_ref.get().await.evict_owner(gone);
    if !removed_items.is_empty() {
        iface_ref.get().await.persist();
    }

    let emitter = iface_ref.signal_emitter();
    for entry in &removed_items {
        tracing::info!(%entry, "item unregistered (owner left the bus)");
        Watcher::status_notifier_item_unregistered(emitter, entry).await?;
    }
    // Logged only. No StatusNotifierHostUnregistered signal: a bar restart is
    // transient by design, and IsStatusNotifierHostRegistered stays true (see
    // the property for why).
    if host_now_empty {
        tracing::info!("last host left the bus");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    init_logging();

    let mut sigterm = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    let mut sigint = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;

    tokio::select! {
        result = serve() => result.map(|never| match never {}),
        _ = sigterm.recv() => {
            tracing::info!("SIGTERM received, shutting down");
            Ok(())
        }
        _ = sigint.recv() => {
            tracing::info!("SIGINT received, shutting down");
            Ok(())
        }
    }
}

fn init_logging() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
}

async fn serve() -> Result<Infallible> {
    let name = WellKnownName::try_from(WATCHER_NAME).context("invalid well-known name")?;

    // zbus 6 defers the session address lookup to build(), so one context
    // covers both a missing bus address and a failed connect.
    let conn = zbus::connection::Builder::session()
        .build()
        .await
        .context("failed to build the D-Bus connection")?;

    // Restore the registry a previous instance mirrored to disk, keeping only
    // items whose bus connection is still alive. Apps that register exactly
    // once (Electron) are then still listed after a restart of this daemon.
    let dbus = DBusProxy::new(&conn)
        .await
        .context("failed to create the org.freedesktop.DBus proxy")?;
    let state_path = default_state_path();
    let mut restored = Vec::new();
    if let Some(path) = &state_path {
        if let Ok(text) = std::fs::read_to_string(path) {
            for r in parse_state(&text) {
                let owner = zbus::names::BusName::try_from(r.owner.as_str());
                let alive = match owner {
                    Ok(name) => dbus.name_has_owner(name).await.unwrap_or(false),
                    Err(_) => false,
                };
                if alive {
                    tracing::info!(entry = %r.entry, "item restored from disk");
                    restored.push(r);
                } else {
                    tracing::info!(entry = %r.entry, "stale item on disk, dropped");
                }
            }
        }
    } else {
        tracing::warn!("XDG_RUNTIME_DIR unset; the item registry will not survive restarts");
    }
    let restored_entries: Vec<String> = restored.iter().map(|r| r.entry.clone()).collect();

    // Serve the object first, then claim the name, so we answer correctly the instant
    // anyone notices us.
    let watcher = Watcher::with_state(state_path, restored);
    watcher.persist();
    conn.object_server()
        .at(WATCHER_PATH, watcher)
        .await
        .context("failed to register the watcher object")?;

    let reply = conn
        .request_name_with_flags(
            name,
            RequestNameFlags::REPLACE_EXISTING | RequestNameFlags::DO_NOT_QUEUE,
        )
        .await
        .context("RequestName failed")?;

    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
            tracing::info!("owning {WATCHER_NAME}");
        }
        other => {
            anyhow::bail!(
                "could not become the primary owner of {WATCHER_NAME} ({other:?}); \
                 another watcher is already running and would not yield the name"
            );
        }
    }

    // Watch the bus for connections dropping so we can evict their registrations.
    let mut name_changes = dbus
        .receive_name_owner_changed()
        .await
        .context("failed to subscribe to NameOwnerChanged")?;

    let iface_ref = conn
        .object_server()
        .interface::<_, Watcher>(WATCHER_PATH)
        .await
        .context("failed to look up the served watcher interface")?;

    // Hosts that attached to the previous instance re-read the property when
    // the name reappears; the signals cover hosts that only listen.
    for entry in &restored_entries {
        let _ = Watcher::status_notifier_item_registered(iface_ref.signal_emitter(), entry).await;
    }

    tracing::info!(restored = restored_entries.len(), "ready");

    while let Some(signal) = name_changes.next().await {
        let args = match signal.args() {
            Ok(args) => args,
            Err(err) => {
                tracing::warn!(%err, "could not parse NameOwnerChanged");
                continue;
            }
        };
        // A non-empty new owner means the name was *acquired*, not lost.
        if args.new_owner.is_some() {
            continue;
        }
        let gone = args.name.to_string();
        if let Err(err) = handle_name_lost(&iface_ref, &gone).await {
            tracing::warn!(%err, name = %gone, "failed to handle a lost name");
        }
    }

    anyhow::bail!("lost the D-Bus connection")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(entry: &str, owner: &str) -> Registration {
        Registration {
            entry: entry.to_string(),
            owner: owner.to_string(),
        }
    }

    #[test]
    fn state_round_trips_and_skips_malformed_lines() {
        let items = vec![
            reg(
                "org.freedesktop.StatusNotifierItem-1-1/StatusNotifierItem/1",
                ":1.500",
            ),
            reg(
                ":1.132/org/ayatana/NotificationItem/indicator_solaar",
                ":1.132",
            ),
        ];
        let text = render_state(&items);
        let back = parse_state(&format!("{text}\nno-tab-here\n\t:1.9\n"));
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].entry, items[0].entry);
        assert_eq!(back[0].owner, ":1.500");
        assert_eq!(back[1].entry, items[1].entry);
    }

    #[test]
    fn persist_is_a_noop_without_a_state_path() {
        let w = Watcher::default();
        w.add_item(reg("x/StatusNotifierItem", ":1.1"));
        w.persist(); // must not panic or touch the filesystem
    }

    #[test]
    fn for_item_object_path_binds_to_sender() {
        // Item lives on the sender's connection at the given path.
        let r = Registration::for_item("/StatusNotifierItem", ":1.42");
        assert_eq!(r.entry, ":1.42/StatusNotifierItem");
        assert_eq!(r.owner, ":1.42");
    }

    #[test]
    fn for_item_bus_name_with_path_keeps_the_path() {
        // Chromium/Electron (Slack, 2026-09) registers "busname/path". 0.1.1
        // appended the default path to it and Waybar rejected the item.
        let r = Registration::for_item(
            "org.freedesktop.StatusNotifierItem-947574-1/StatusNotifierItem/1",
            ":1.500",
        );
        assert_eq!(
            r.entry,
            "org.freedesktop.StatusNotifierItem-947574-1/StatusNotifierItem/1"
        );
        assert_eq!(r.owner, ":1.500");
    }

    #[test]
    fn for_item_bus_name_uses_default_path() {
        // `service` is a bus name; item lives at the well-known path.
        let r = Registration::for_item("org.kde.StatusNotifierItem-42-1", ":1.7");
        assert_eq!(
            r.entry,
            "org.kde.StatusNotifierItem-42-1/StatusNotifierItem"
        );
        assert_eq!(r.owner, ":1.7");
    }

    #[test]
    fn for_item_missing_sender_falls_back_to_service() {
        let r = Registration::for_item("org.kde.StatusNotifierItem-9-1", "");
        assert_eq!(r.entry, "org.kde.StatusNotifierItem-9-1/StatusNotifierItem");
        assert_eq!(r.owner, "org.kde.StatusNotifierItem-9-1");
    }

    #[test]
    fn add_item_deduplicates_by_entry() {
        let w = Watcher::default();
        assert!(w.add_item(reg(":1.5/StatusNotifierItem", ":1.5")));
        // Same entry again (even from another owner) is a no-op.
        assert!(!w.add_item(reg(":1.5/StatusNotifierItem", ":1.6")));
        assert_eq!(w.items.lock().unwrap().len(), 1);
    }

    #[test]
    fn add_host_deduplicates_by_entry() {
        let w = Watcher::default();
        assert!(w.add_host(reg("org.kde.StatusNotifierHost-waybar", ":1.9")));
        assert!(!w.add_host(reg("org.kde.StatusNotifierHost-waybar", ":1.9")));
        assert_eq!(w.hosts.lock().unwrap().len(), 1);
    }

    #[test]
    fn evict_owner_removes_only_that_owners_items() {
        let w = Watcher::default();
        w.add_item(reg(":1.5/StatusNotifierItem", ":1.5"));
        w.add_item(reg(":1.5/OtherItem", ":1.5"));
        w.add_item(reg(":1.8/StatusNotifierItem", ":1.8"));

        let (removed, host_now_empty) = w.evict_owner(":1.5");
        assert_eq!(removed, vec![":1.5/StatusNotifierItem", ":1.5/OtherItem"]);
        assert!(!host_now_empty, "no hosts were registered at all");
        assert_eq!(w.items.lock().unwrap().len(), 1);
        assert_eq!(w.items.lock().unwrap()[0].entry, ":1.8/StatusNotifierItem");
    }

    #[test]
    fn evict_owner_reports_when_last_host_leaves() {
        let w = Watcher::default();
        w.add_host(reg("org.kde.StatusNotifierHost-waybar", ":1.9"));

        // An unrelated name vanishing doesn't count as losing the last host.
        let (removed, host_now_empty) = w.evict_owner(":1.3");
        assert!(removed.is_empty());
        assert!(!host_now_empty);

        // The actual host leaving does.
        let (removed, host_now_empty) = w.evict_owner(":1.9");
        assert!(removed.is_empty());
        assert!(host_now_empty);

        // And with zero hosts left, another eviction is not a transition.
        let (_, host_now_empty) = w.evict_owner(":1.9");
        assert!(!host_now_empty);
    }

    #[test]
    fn evict_unknown_owner_is_a_noop() {
        let w = Watcher::default();
        w.add_item(reg(":1.5/StatusNotifierItem", ":1.5"));
        let (removed, host_now_empty) = w.evict_owner(":1.999");
        assert!(removed.is_empty());
        assert!(!host_now_empty);
        assert_eq!(w.items.lock().unwrap().len(), 1);
    }
}
