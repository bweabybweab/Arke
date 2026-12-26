// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Global search ("this PC" scope): the index is built only when enabled in settings (off by
//! default).
//!
//! - Indexes local fixed drives (no network or removable drives), stored at
//!   `%LOCALAPPDATA%\Arke\index.bin`.
//! - The walk runs on a background thread at lowest I/O priority (`THREAD_MODE_BACKGROUND_BEGIN`).
//!   A hard disk is walked by one thread, depth first, one partition after the other
//!   ([`root_drives`], #1329).
//! - Core logic is in `arke_core::index_service`; this module handles toggling, status and
//!   dispatching queries.
//! - With the optional background service (`arke-indexd`) installed, NTFS drives update live from
//!   the USN journal and changes made while closed are caught up on next start. Install/remove goes
//!   through UAC.
//! - Network locations (SMB shares, mapped drives) are indexed too while "add network drives and
//!   recently opened shares automatically" is on (`Settings::search_network_auto`, the default),
//!   except WebDAV ones (SharePoint libraries and the like): walking those whole gets the
//!   connection dropped (#1592), so they only join when added by hand. Each location can be opted
//!   in or out from the sidebar context menu (`Settings::search_network`,
//!   `Settings::search_network_excluded`) and gets its own index and cache file, so a slow or offline share
//!   never holds up local drives. Unreachable shares use the last cache (no rebuild, results stay)
//!   and are probed again when Arke regains focus. Full rewalks happen at most daily; otherwise the
//!   watcher keeps them current. A share reached both through a mapped drive and as
//!   `\\server\share` is indexed once.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};

use arke_core::Fs;
use arke_core::index::{IndexHit, ItemSink, RootDrive};
use arke_core::index_query::{self as iq, BestBy, NameMatch, Wanted};
use arke_core::index_service::{IndexOptions, IndexService, IndexSet, IndexStatus, OpenSearches};
use arke_core::journal::Journal;
use gpui::{App, AppContext, Context, Entity, Global, Subscription, Task};

use crate::settings::SettingsStore;
use crate::shell::{PlaceKind, Shell};

#[cfg(windows)]
mod everything;

/// Visited items at most added to one query's results.
const FRECENT_MAX: usize = 32;
#[cfg(windows)]
const PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Ranking signals: the visit history plus the profile and system folders (from the environment,
/// read once).
fn rank_signals(
    history: Option<Arc<arke_core::frecency::FrecencySnapshot>>,
) -> arke_core::rank::RankSignals {
    static FOLDERS: std::sync::OnceLock<(Option<PathBuf>, Vec<PathBuf>)> =
        std::sync::OnceLock::new();
    let (home, system) = FOLDERS.get_or_init(|| {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let home = var("USERPROFILE");
        let mut system: Vec<PathBuf> = [
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramData",
        ]
        .into_iter()
        .filter_map(var)
        .collect();
        if let Some(home) = &home {
            system.push(home.join("AppData"));
        }
        (home, system)
    });
    arke_core::rank::RankSignals::new(history, home.as_deref(), system)
}

/// Which roots to index.
#[derive(Clone)]
pub(crate) enum Roots {
    /// Local fixed drives (discovered in the background)
    LocalDrives,
    /// Explicit roots (tests)
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests use fixed roots"))]
    Fixed(Vec<PathBuf>),
}

/// Most items one network location's index holds. A share can be far larger than anyone searches
/// (a NAS with years of files), and walking all of it keeps the NAS and Arke busy for hours.
const NET_MAX_ITEMS: usize = 2_000_000;
/// Folders of one network location listed at once while indexing it. Listing a folder on a share
/// is a round trip that the server answers from its disks: one at a time, a share of 1.4 million
/// items took eight minutes; eight at once (with large fetches) take a little over three.
const NET_THREADS: usize = 8;

/// The network locations' index services, for searches on background threads (see
/// [`indexed_tree`]).
static NET_SERVICES: parking_lot::RwLock<Vec<Arc<IndexService>>> =
    parking_lot::RwLock::new(Vec::new());

/// The local drives' index (a service per drive), for searches on background threads (see
/// [`indexed_tree`]). Weak: turning global search off drops the services, and with them this.
static LOCAL_SERVICE: parking_lot::RwLock<Option<Weak<LocalSearch>>> =
    parking_lot::RwLock::new(None);

/// Everything below `dir` from the index of the drive or network location it is in, handed to
/// `found` as found, so a search there doesn't walk all of it (#563); `None` when no current
/// index covers it. Background threads only.
pub(crate) fn indexed_tree(
    dir: &std::path::Path,
    show_hidden: bool,
    cancel: &AtomicBool,
    found: &mut ItemSink<'_>,
) -> Option<arke_core::index::IndexedTree> {
    let services = NET_SERVICES.read().clone();
    let mut handed = false;
    for service in services {
        let tree = service.items_under(dir, show_hidden, cancel, &mut |item| {
            handed = true;
            found(item)
        });
        // Once one handed over items, it was the one covering `dir`, even if it stopped.
        if tree.is_some() || handed {
            return tree;
        }
    }
    let local = LOCAL_SERVICE.read().as_ref()?.upgrade()?;
    local.native.items_under(dir, show_hidden, cancel, found)
}

/// Index of one network location.
pub(crate) struct NetIndex {
    pub(crate) root: PathBuf,
    service: Option<Arc<IndexService>>,
    pub(crate) status: IndexStatus,
    /// Unreachable at last probe (using the cache, not updating)
    pub(crate) offline: bool,
    /// Opened during this session (the NAS is awake); only then is it watched and updated,
    /// otherwise the cache is used
    pub(crate) awake: bool,
    worker: Option<Task<()>>,
}

pub(crate) struct LocalSearch {
    native: Arc<IndexSet>,
    native_roots: Vec<PathBuf>,
    retired: Arc<AtomicBool>,
    #[cfg(windows)]
    external: Option<Arc<everything::Source>>,
}

impl LocalSearch {
    pub(crate) fn everything_roots(&self) -> &[PathBuf] {
        #[cfg(windows)]
        if let Some(source) = &self.external {
            return &source.roots;
        }
        &[]
    }

    pub(crate) fn current(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
    }

    pub(crate) fn failed(&self) -> bool {
        #[cfg(windows)]
        if let Some(source) = &self.external {
            return source.failed.load(Ordering::Acquire);
        }
        false
    }

    pub(crate) fn search_until(
        &self,
        query: &str,
        clock: iq::Clock,
        wanted: Wanted,
        limit: usize,
        show_hidden: bool,
        signals: &arke_core::rank::RankSignals,
        cancel: &AtomicBool,
    ) -> Option<(Vec<IndexHit>, bool)> {
        if !self.current() || cancel.load(Ordering::Relaxed) {
            return None;
        }
        let hits = self
            .native
            .search_until(query, clock, wanted, limit, show_hidden, cancel)?;
        #[cfg(not(windows))]
        let _ = signals;
        #[cfg(windows)]
        if let Some(source) = &self.external {
            if self.failed() {
                return Some((hits, true));
            }
            let parsed = iq::Query {
                names: wanted.names,
                best: wanted.best,
                ..iq::Query::parse(query, clock)
            };
            let result = source.search(&parsed, limit, show_hidden, signals, cancel);
            if !self.current() || cancel.load(Ordering::Relaxed) {
                return None;
            }
            return match result {
                Ok((extra, incomplete)) => Some((
                    arke_core::rank::merge(hits, extra, &parsed, signals, limit),
                    incomplete,
                )),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => None,
                Err(_) => {
                    if !source.failed.swap(true, Ordering::AcqRel) {
                        let _ = source.failure.try_send(());
                    }
                    Some((hits, true))
                }
            };
        }
        Some((hits, false))
    }
}

#[cfg(windows)]
fn partition(
    roots: Vec<PathBuf>,
    filesystem: impl Fn(&std::path::Path) -> Option<String>,
    probe: impl FnOnce(&[(u8, bool)]) -> std::io::Result<Vec<u8>>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let letters: Vec<_> = roots
        .iter()
        .filter_map(|root| {
            let drive = drive_of(root)? as u8;
            let fs = filesystem(root)?;
            let ntfs = fs.eq_ignore_ascii_case("NTFS");
            (ntfs || fs.eq_ignore_ascii_case("ReFS")).then_some((drive, ntfs))
        })
        .collect();
    if letters.is_empty() {
        return (roots, Vec::new());
    }
    let covered = probe(&letters).unwrap_or_default();
    roots
        .into_iter()
        .partition(|r| !drive_of(r).is_some_and(|d| covered.contains(&(d as u8))))
}

#[cfg(windows)]
fn ownership(
    roots: Vec<PathBuf>,
    shell: &dyn Shell,
    cancel: &AtomicBool,
) -> (
    Vec<PathBuf>,
    Option<(Vec<PathBuf>, arke_core::dirsize::Profiles)>,
) {
    let Some(profiles) = crate::platform::sys::search_service_profiles() else {
        return (roots, None);
    };
    let (native, external) = partition(
        roots,
        |r| shell.volume_info(r).map(|v| v.file_system),
        |letters| crate::platform::everything::indexed_drives(letters, cancel),
    );
    (
        native,
        (!external.is_empty()).then_some((external, profiles)),
    )
}

pub(crate) struct GlobalSearch {
    /// Network locations added by the user (same order as settings)
    pub(crate) net: Vec<NetIndex>,
    /// Skip build and package cache folders (from settings)
    skip_build_dirs: bool,
    /// Local drives and folders excluded from the index (from settings)
    skipped_drives: Vec<PathBuf>,
    excluded: Vec<PathBuf>,
    /// The default exclusions added back (from settings).
    added_back: Vec<String>,
    fs: Arc<dyn Fs>,
    shell: Arc<dyn Shell>,
    roots: Roots,
    cache: Option<PathBuf>,
    enabled: bool,
    service: Option<Arc<LocalSearch>>,
    everything: bool,
    generation: CancelOnDrop,
    /// Disconnected once the previous generation's native caches can be reopened.
    retiring: Option<flume::Receiver<()>>,
    #[cfg(windows)]
    probe: Option<Task<()>>,
    #[cfg(windows)]
    coverage_timer: Option<Task<()>>,
    #[cfg(windows)]
    refresh_timer: Option<Task<()>>,
    #[cfg(windows)]
    retry_after: Option<std::time::Instant>,
    #[cfg(windows)]
    returned: Vec<PathBuf>,
    /// The "this PC" searches on screen: every index started here tells them of the changes that
    /// concern them (#2343). Outlives the indexes, so one that is started over finds them.
    searches: Arc<OpenSearches>,
    pub(crate) status: IndexStatus,
    /// Whether the background service is installed (`None`: not asked yet, or a system without
    /// one)
    pub(crate) service_installed: Option<bool>,
    /// The installed service's version when it isn't this Arke's (its program was copied at
    /// install and stays as it was when Arke updates): Settings offers to update it.
    pub(crate) service_outdated: Option<String>,
    /// Install or remove in progress (waiting for UAC consent)
    pub(crate) service_busy: bool,
    _settings: Subscription,
    /// Saves what the index services recorded when Arke quits ([`Self::save_before_quit`]).
    _quit: Subscription,
    worker: Option<Task<()>>,
}

struct GlobalSearchHandle(Entity<GlobalSearch>);

impl Global for GlobalSearchHandle {}

impl GlobalSearch {
    /// Create (or reuse the existing one). On/off follows the `global_search` setting.
    pub(crate) fn init(
        fs: Arc<dyn Fs>,
        shell: Arc<dyn Shell>,
        roots: Roots,
        cache: Option<PathBuf>,
        cx: &mut App,
    ) -> Entity<Self> {
        if let Some(handle) = cx.try_global::<GlobalSearchHandle>() {
            return handle.0.clone();
        }
        let settings = SettingsStore::global(cx);
        let entity = cx.new(|cx| {
            let sub = cx.observe(&settings, |this: &mut Self, _, cx| this.sync(cx));
            let mut this = Self {
                net: Vec::new(),
                skip_build_dirs: SettingsStore::global(cx)
                    .read(cx)
                    .settings
                    .search_skip_build_dirs,
                skipped_drives: SettingsStore::global(cx)
                    .read(cx)
                    .settings
                    .search_skipped_drives
                    .clone(),
                excluded: SettingsStore::global(cx)
                    .read(cx)
                    .settings
                    .search_excluded
                    .clone(),
                added_back: SettingsStore::global(cx)
                    .read(cx)
                    .settings
                    .search_defaults_added_back
                    .clone(),
                fs,
                shell,
                roots,
                cache,
                enabled: false,
                everything: false,
                generation: CancelOnDrop(Arc::default()),
                retiring: None,
                #[cfg(windows)]
                probe: None,
                #[cfg(windows)]
                coverage_timer: None,
                #[cfg(windows)]
                refresh_timer: None,
                #[cfg(windows)]
                retry_after: None,
                #[cfg(windows)]
                returned: Vec::new(),
                service: None,
                searches: Arc::default(),
                status: IndexStatus::default(),
                service_installed: None,
                service_outdated: None,
                service_busy: false,
                _settings: sub,
                _quit: cx.on_app_quit(Self::save_before_quit),
                worker: None,
            };
            this.sync(cx);
            this
        });
        cx.set_global(GlobalSearchHandle(entity.clone()));
        entity
    }

    /// Quitting: what the index services recorded since their last checkpoint is saved, so what
    /// was added while Arke ran is found after it starts again, also without the search service
    /// (whose journal would replay it). Written on a background thread; nothing to write, no
    /// write.
    fn save_before_quit(&mut self, cx: &mut Context<Self>) -> impl Future<Output = ()> + use<> {
        let local = self.service.clone();
        let retiring = self.retiring.clone();
        let services: Vec<Arc<IndexService>> = self
            .net
            .iter()
            .filter_map(|n| n.service.as_ref())
            .cloned()
            .collect();
        let background = cx.background_executor().clone();
        async move {
            if let Some(retiring) = retiring {
                let _ = retiring.recv_async().await;
            }
            if local.is_none() && services.is_empty() {
                return;
            }
            background
                .spawn(async move {
                    if let Some(local) = local {
                        local.native.save_changes();
                    }
                    for service in services {
                        service.save_changes();
                    }
                })
                .await;
        }
    }

    #[cfg(all(test, windows))]
    pub(crate) fn inject_everything(
        &mut self,
        query: fn(
            &str,
            BestBy,
            &AtomicBool,
            &mut dyn FnMut(crate::platform::everything::Item) -> bool,
        ) -> std::io::Result<bool>,
        cx: &mut Context<Self>,
    ) {
        self.generation = CancelOnDrop(Arc::default());
        self.worker = None;
        let native = IndexSet::start(
            Arc::clone(&self.fs),
            local_index_options(
                vec![],
                vec![],
                None,
                None,
                can_build(false),
                false,
                vec![],
                Default::default(),
            ),
            || {},
        );
        let (tx, rx) = flume::bounded(1);
        let mut source = everything::Source::new(
            vec![r"C:\".into()],
            Arc::clone(&self.fs),
            arke_core::dirsize::Profiles {
                dir: r"C:\Users".into(),
                mine: None,
            },
            Default::default(),
            tx,
        );
        source.query = query;
        self.worker = Some(cx.spawn(async move |this, cx| {
            if rx.recv_async().await.is_ok() {
                let _ = this.update(cx, Self::refresh_status);
            }
        }));
        self.service = Some(Arc::new(LocalSearch {
            native: Arc::new(native),
            native_roots: Vec::new(),
            retired: Arc::clone(&self.generation.0),
            external: Some(Arc::new(source)),
        }));
        self.watch_everything(cx);
        self.refresh_status(cx);
        self.searches.all_changed();
        cx.notify();
    }

    pub(crate) fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalSearchHandle>().map(|h| h.0.clone())
    }

    pub(crate) const fn enabled(&self) -> bool {
        self.enabled
    }

    /// The "this PC" searches on screen, for one to join.
    pub(crate) const fn searches(&self) -> &Arc<OpenSearches> {
        &self.searches
    }

    /// Turn on global search (writes the setting; `sync` then starts it).
    pub(crate) fn enable(cx: &mut App) {
        SettingsStore::global(cx).update(cx, |s, cx| s.update(|st| st.global_search = true, cx));
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let store = SettingsStore::global(cx).read(cx);
        let settings = &store.settings;
        let want = settings.global_search;
        let skip = settings.search_skip_build_dirs;
        // The history's use is read from other threads too (the integration API's `search`).
        crate::search_history::publish_used(settings.search_history);
        let scope = (
            settings.search_skipped_drives.clone(),
            settings.search_excluded.clone(),
        );
        let want_net = if want {
            let real = matches!(self.roots, Roots::LocalDrives);
            let drives = if real {
                crate::platform::sys::network_drive_roots()
            } else {
                Vec::new()
            };
            // The shares opened lately are the session's (`session_state.rs`).
            let shares = store.state.get().net_places.clone();
            // Where a mapped drive points comes from Windows' own record, no network access.
            one_walk_per_share(
                settings.searched_network(&drives, &shares, network_target),
                |root| real.then(|| network_target(root)).flatten(),
            )
        } else {
            Vec::new()
        };
        let everything = cfg!(windows)
            && want
            && settings.search_everything
            && matches!(self.roots, Roots::LocalDrives);
        let drives_changed = skip != self.skip_build_dirs || scope.0 != self.skipped_drives;
        let rules_changed =
            scope.1 != self.excluded || settings.search_defaults_added_back != self.added_back;
        let restart = want != self.enabled
            || everything != self.everything
            || drives_changed
            || (rules_changed && self.service.is_none());
        if skip != self.skip_build_dirs {
            self.net.clear();
        }
        self.skip_build_dirs = skip;
        (self.skipped_drives, self.excluded) = scope;
        self.added_back
            .clone_from(&settings.search_defaults_added_back);
        self.everything = everything;
        self.enabled = want;
        if restart {
            self.restart(false, cx);
        } else if rules_changed && let Some(local) = &self.service {
            local.native.set_defaults_added_back(&self.added_back);
            local.native.set_excluded(self.excluded.clone());
            #[cfg(windows)]
            if let Some(source) = &local.external {
                self.generation = CancelOnDrop(Arc::default());
                *source.rules.write() = Arc::new(arke_core::index::BuildRules {
                    skip_build_dirs: skip,
                    excluded: self.excluded.clone(),
                    defaults: default_exclusions(true, &self.added_back),
                    ..Default::default()
                });
                self.service = Some(Arc::new(LocalSearch {
                    native: Arc::clone(&local.native),
                    native_roots: local.native_roots.clone(),
                    external: Some(Arc::clone(source)),
                    retired: Arc::clone(&self.generation.0),
                }));
                self.watch_everything(cx);
            }
            self.searches.all_changed();
        }
        self.sync_net(&want_net, cx);
    }

    #[cfg(windows)]
    fn watch_everything(&mut self, cx: &mut Context<Self>) {
        self.probe = None;
        self.coverage_timer = self.everything.then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(PROBE_INTERVAL).await;
                    if this.update(cx, Self::recheck_everything).is_err() {
                        break;
                    }
                }
            })
        });
        let Some(source) = self
            .service
            .as_ref()
            .and_then(|local| local.external.clone())
        else {
            self.refresh_timer = None;
            return;
        };
        let retired = Arc::clone(&self.generation.0);
        let searches = Arc::clone(&self.searches);
        self.refresh_timer = Some(cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(2))
                    .await;
                if retired.load(Ordering::Acquire) {
                    break;
                }
                let searches = Arc::clone(&searches);
                let source = Arc::clone(&source);
                let cancel = Arc::clone(&retired);
                cx.background_executor()
                    .spawn(async move {
                        if !cancel.load(Ordering::Acquire) && !source.failed.load(Ordering::Acquire)
                        {
                            searches.refresh_external(|path| source.present(path, &cancel));
                        }
                    })
                    .await;
            }
        }));
    }

    #[cfg(windows)]
    pub(crate) fn recheck_everything(&mut self, cx: &mut Context<Self>) {
        if !self.everything
            || self.service.is_none()
            || self.probe.is_some()
            || self
                .retry_after
                .is_some_and(|until| cx.background_executor().now() < until)
        {
            return;
        }
        let shell = Arc::clone(&self.shell);
        let skipped = self.skipped_drives.clone();
        let cancel = Arc::clone(&self.generation.0);
        let (tx, rx) = flume::bounded(1);
        crate::explorer::spawn_thread("everything-drives", move || {
            let roots = without_skipped(local_drives(shell.as_ref()), &skipped);
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let (native, external) = ownership(roots, shell.as_ref(), &cancel);
            if !cancel.load(Ordering::Acquire) {
                let _ = tx.send((native, external.map_or_default(|(roots, _)| roots)));
            }
        });
        self.probe = Some(cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            let _ = this.update(cx, |this, cx| {
                if let Some(task) = this.probe.take() {
                    task.detach();
                }
                if let Ok((native, external)) = result
                    && let Some(local) = &this.service
                {
                    let same = |a: &[PathBuf], b: &[PathBuf]| {
                        a.len() == b.len()
                            && a.iter()
                                .all(|p| b.iter().any(|q| arke_core::path::same(p, q)))
                    };
                    if !same(&native, &local.native_roots)
                        || !same(&external, local.everything_roots())
                    {
                        this.restart(false, cx);
                    }
                }
            });
        }));
    }

    fn restart(&mut self, bypass: bool, cx: &mut Context<Self>) {
        #[cfg(windows)]
        {
            self.coverage_timer = None;
            self.refresh_timer = None;
            self.probe = None;
            if bypass {
                self.retry_after = Some(cx.background_executor().now() + PROBE_INTERVAL);
            }
            if let Some(local) = &self.service {
                for root in local.everything_roots() {
                    if !self.returned.contains(root) {
                        self.returned.push(root.clone());
                    }
                }
            }
        }
        self.generation = CancelOnDrop(Arc::default());
        self.worker = None;
        if let Some(local) = self.service.take() {
            let (done, wait) = flume::bounded(0);
            self.retiring = Some(wait);
            crate::explorer::spawn_thread("index-retire", move || {
                local.native.retire();
                drop(done);
            });
        }
        self.status = IndexStatus::default();
        self.publish_services();
        if self.enabled {
            self.start(bypass, cx);
        }
        self.searches.all_changed();
        cx.notify();
    }

    fn start(&mut self, bypass: bool, cx: &mut Context<Self>) {
        let retired = Arc::clone(&self.generation.0);
        let probe = self.everything && !bypass;
        #[cfg(windows)]
        let probe = probe
            && self
                .retry_after
                .is_none_or(|until| cx.background_executor().now() >= until);
        #[cfg(not(windows))]
        let _ = probe;
        let fs = Arc::clone(&self.fs);
        let shell = Arc::clone(&self.shell);
        let roots = self.roots.clone();
        let real = matches!(roots, Roots::LocalDrives);
        let skip_build_dirs = self.skip_build_dirs;
        let skipped_drives = self.skipped_drives.clone();
        let excluded = self.excluded.clone();
        let added_back = self.added_back.clone();
        let cache = self.cache.clone();
        let searches = Arc::clone(&self.searches);
        let (changed_tx, changed_rx) = flume::bounded::<()>(1);
        let (service_tx, service_rx) =
            flume::bounded::<(Arc<LocalSearch>, bool, Option<String>)>(1);
        let retiring = self.retiring.clone();
        crate::explorer::spawn_thread("index-roots", move || {
            if let Some(retiring) = retiring {
                let _ = retiring.recv();
                if retired.load(Ordering::Acquire) {
                    return;
                }
            }
            // The background service only applies to real drives, not the fake ones in tests.
            let installed = matches!(roots, Roots::LocalDrives)
                && crate::platform::sys::search_service_installed();
            let outdated = installed
                .then(|| service_outdated(crate::platform::sys::search_service_version()))
                .flatten();
            let roots = match roots {
                Roots::Fixed(roots) => roots,
                Roots::LocalDrives => local_drives(shell.as_ref()),
            };
            let roots = without_skipped(roots, &skipped_drives);
            #[cfg(windows)]
            let (roots, external) = if probe {
                ownership(roots, shell.as_ref(), &retired)
            } else {
                (roots, None)
            };
            if retired.load(Ordering::Acquire) {
                return;
            }
            let cache = cache.filter(|_| !roots.is_empty());
            let defaults = default_exclusions(real, &added_back);
            #[cfg(windows)]
            let external = external.map(|(covered, profiles)| {
                Arc::new(everything::Source::new(
                    covered,
                    Arc::clone(&fs),
                    profiles,
                    arke_core::index::BuildRules {
                        skip_build_dirs,
                        excluded: excluded.clone(),
                        defaults: defaults.clone(),
                        ..Default::default()
                    },
                    changed_tx.clone(),
                ))
            });
            let native_roots = roots.clone();
            log::info!("global search index roots: {roots:?}");
            // Only real drives are asked about their disks; the fake ones in tests have none.
            let drives = if real {
                root_drives(&roots, crate::platform::sys::drive_seeks, |root| {
                    shell.drive_key(root)
                })
            } else {
                Vec::new()
            };
            let options = IndexOptions {
                searches,
                ..local_index_options(
                    roots,
                    drives,
                    cache,
                    installed.then(|| {
                        Arc::new(crate::platform::sys::SearchServiceJournal::new())
                            as Arc<dyn Journal>
                    }),
                    can_build(real),
                    skip_build_dirs,
                    excluded,
                    defaults,
                )
            };
            if retired.load(Ordering::Acquire) {
                return;
            }
            let native = Arc::new(IndexSet::start(fs, options, move || {
                let _ = changed_tx.try_send(());
            }));
            let service = LocalSearch {
                native,
                native_roots,
                retired,
                #[cfg(windows)]
                external,
            };
            let _ = service_tx.send((Arc::new(service), installed, outdated));
        });
        self.worker = Some(cx.spawn(async move |this, cx| {
            let Ok((service, installed, outdated)) = service_rx.recv_async().await else {
                return;
            };
            let stored = this.update(cx, |this, cx| {
                if !service.current() {
                    return;
                }
                this.retiring = None;
                this.joined(service.native.status());
                this.service = Some(service);
                #[cfg(windows)]
                {
                    this.returned.retain(|r| {
                        this.service
                            .as_ref()
                            .is_some_and(|s| !s.everything_roots().contains(r))
                    });
                    this.watch_everything(cx);
                }
                this.searches.all_changed();
                cx.notify();
                // Only Windows and Linux have the service to offer; elsewhere nothing asks about
                // it, so the search panel shows no button to install it.
                this.service_installed =
                    (cfg!(windows) || cfg!(target_os = "linux")).then_some(installed);
                this.service_outdated = outdated;
                this.refresh_status(cx);
            });
            if stored.is_err() {
                return;
            }
            // The service notifies on status changes, and periodically while building.
            while changed_rx.recv_async().await.is_ok() {
                while changed_rx.try_recv().is_ok() {}
                if this.update(cx, Self::refresh_status).is_err() {
                    return;
                }
            }
        }));
    }

    /// An index is about to be searched along with the others (or alone). If it is loaded already
    /// (`status` has a count), it said so before searches could reach it, and the ones on screen
    /// are asked again; otherwise it says so once it is. They run after this update.
    fn joined(&self, status: IndexStatus) {
        if status.count.is_some() {
            self.searches.all_changed();
        }
    }

    /// Sync network locations with settings: stop removed ones (dropping the service stops
    /// watching), start new ones.
    fn sync_net(&mut self, want: &[PathBuf], cx: &mut Context<Self>) {
        let before = self.net.len();
        self.net.retain(|n| want.contains(&n.root));
        let mut changed = before != self.net.len();
        if changed {
            // What was found there goes.
            self.searches.all_changed();
        }
        for root in want {
            if !self.net.iter().any(|n| n.root == *root) {
                self.net.push(NetIndex {
                    root: root.clone(),
                    service: None,
                    status: IndexStatus::default(),
                    offline: false,
                    // Fake test drives count as awake from the start.
                    awake: !matches!(self.roots, Roots::LocalDrives),
                    worker: None,
                });
                self.start_net(root.clone(), cx);
                changed = true;
            }
        }
        self.publish_services();
        if changed {
            cx.notify();
        }
    }

    /// Makes the local drives' and the network locations' indexes available to searches below
    /// them ([`indexed_tree`]). Called whenever one of them is started or dropped.
    fn publish_services(&self) {
        *NET_SERVICES.write() = self.net.iter().filter_map(|n| n.service.clone()).collect();
        *LOCAL_SERVICE.write() = self
            .enabled
            .then(|| self.service.as_ref().map_or_default(Arc::downgrade));
    }

    /// Start indexing a network location. If not opened yet this session (NAS may be asleep), read
    /// only the cache. If opened, probe the server (a few seconds max): reachable means watch and
    /// rewalk when stale (weekly, one connection); otherwise cache only.
    fn start_net(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let fs = Arc::clone(&self.fs);
        let real = matches!(self.roots, Roots::LocalDrives);
        let awake = self.net.iter().any(|n| n.root == root && n.awake);
        let skip_build_dirs = self.skip_build_dirs;
        let cache_dir = self
            .cache
            .as_ref()
            .and_then(|c| c.parent())
            .map(std::path::Path::to_path_buf);
        let searches = Arc::clone(&self.searches);
        let (changed_tx, changed_rx) = flume::unbounded::<()>();
        let (service_tx, service_rx) = flume::bounded::<(Arc<IndexService>, bool)>(1);
        let key = root.clone();
        crate::explorer::spawn_thread("index-net", move || {
            let online = awake && (!real || reachable(&root));
            log::info!(
                "global search: network location {} ({})",
                root.display(),
                match (awake, online) {
                    (false, _) => "not opened yet, using last cache",
                    (true, true) => "reachable",
                    (true, false) => "unreachable, using last cache",
                }
            );
            // A drive letter mapped to another share gets another cache.
            let target = real
                .then(|| {
                    use arke_core::net::NetProbe as _;
                    crate::platform::sys::SystemNetProbe.unc(&root)
                })
                .flatten();
            let cache = cache_dir.map(|dir| dir.join(net_cache_name(&root, target.as_deref())));
            let options = IndexOptions {
                roots: vec![root],
                // A share: what is behind it is the server's, and each listing waits on the
                // network more than on its disks.
                drives: Vec::new(),
                cache,
                // Each listing waits on the server: several at once, but few enough that the NAS
                // still answers everyone else.
                threads: NET_THREADS,
                thread_init: Arc::new(crate::platform::sys::lower_io_priority),
                // The watcher keeps it current while Arke runs; changes made while it was closed come
                // in with a daily rewalk, which lists again only folders that may have changed.
                refresh_after: std::time::Duration::from_hours(24),
                journal: None,
                can_build: can_build(real),
                skip_build_dirs,
                passive: !online,
                excluded: Vec::new(),
                // The default exclusions are this PC's system folders, not a share's.
                defaults: arke_core::index::DefaultExclusions::default(),
                max_items: Some(NET_MAX_ITEMS),
                // After the first walk, folders whose contents can't have changed aren't listed again.
                incremental: true,
                private_bytes,
                searches,
            };
            let service = IndexService::start(fs, options, move || {
                let _ = changed_tx.send(());
            });
            let _ = service_tx.send((Arc::new(service), awake && !online));
        });
        let slot = key.clone();
        let worker = cx.spawn(async move |this, cx| {
            let Ok((service, offline)) = service_rx.recv_async().await else {
                return;
            };
            let key2 = key.clone();
            let stored = this.update(cx, move |this, cx| {
                this.joined(service.status());
                if let Some(net) = this.net.iter_mut().find(|n| n.root == key2) {
                    net.service = Some(service);
                    net.offline = offline;
                }
                this.refresh_status(cx);
            });
            if stored.is_err() {
                return;
            }
            while changed_rx.recv_async().await.is_ok() {
                while changed_rx.try_recv().is_ok() {}
                if this.update(cx, Self::refresh_status).is_err() {
                    return;
                }
            }
        });
        if let Some(net) = self.net.iter_mut().find(|n| n.root == slot) {
            net.worker = Some(worker);
        }
    }

    /// A path was opened: if it's inside a network location that isn't awake yet, wake its index
    /// (the NAS is up, so it can update).
    pub(crate) fn wake(path: &std::path::Path, cx: &mut App) {
        let Some(global) = Self::global(cx) else {
            return;
        };
        let sleeping: Vec<PathBuf> = global
            .read(cx)
            .net
            .iter()
            .filter(|n| !n.awake && arke_core::path::is_within(path, &n.root))
            .map(|n| n.root.clone())
            .collect();
        if sleeping.is_empty() {
            return;
        }
        global.update(cx, |this, cx| {
            for root in sleeping {
                if let Some(net) = this.net.iter_mut().find(|n| n.root == root) {
                    log::info!("global search: {} opened, updating index", root.display());
                    net.awake = true;
                    net.service = None;
                    net.worker = None;
                    net.offline = false;
                    this.start_net(root, cx);
                }
            }
            this.publish_services();
            cx.notify();
        });
    }

    /// Arke regained focus: probe previously unreachable network locations and restart the ones
    /// that respond.
    pub(crate) fn recheck_network(&mut self, cx: &mut Context<Self>) {
        let offline: Vec<PathBuf> = self
            .net
            .iter()
            .filter(|n| n.offline && n.service.is_some())
            .map(|n| n.root.clone())
            .collect();
        if offline.is_empty() {
            return;
        }
        let (tx, rx) = flume::bounded::<Vec<PathBuf>>(1);
        crate::explorer::spawn_thread("index-net-recheck", move || {
            let _ = tx.send(offline.into_iter().filter(|r| reachable(r)).collect());
        });
        cx.spawn(async move |this, cx| {
            let Ok(back) = rx.recv_async().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                for root in back {
                    if let Some(net) = this.net.iter_mut().find(|n| n.root == root) {
                        net.service = None;
                        net.worker = None;
                        net.offline = false;
                        this.start_net(root, cx);
                    }
                }
                this.publish_services();
            });
        })
        .detach();
    }

    fn refresh_status(&mut self, cx: &mut Context<Self>) {
        if self.service.as_ref().is_some_and(|s| s.failed()) {
            self.restart(true, cx);
            return;
        }
        self.publish_services();
        for net in &mut self.net {
            let status = net.service.as_ref().map_or_default(|s| s.status());
            if status != net.status {
                net.status = status;
                cx.notify();
            }
        }
        let status = self.service.as_ref().map_or_default(|s| s.native.status());
        #[cfg(windows)]
        if !self.returned.is_empty()
            && let Some(local) = &self.service
        {
            local.native.refresh_returned(&mut self.returned);
        }
        if status != self.status {
            self.status = status;
            cx.notify();
        }
    }

    /// The local drives' index service, for folder sizes (it answers only for volumes it follows
    /// live through the change journal).
    pub(crate) fn local_service(cx: &App) -> Option<Arc<IndexSet>> {
        Self::local_search(cx).map(|s| Arc::clone(&s.native))
    }

    pub(crate) fn everything_roots(&self) -> &[PathBuf] {
        self.service.as_ref().map_or(&[], |s| s.everything_roots())
    }

    pub(crate) fn everything_only(&self) -> bool {
        !self.everything_roots().is_empty()
            && self
                .service
                .as_ref()
                .is_some_and(|s| s.native_roots.is_empty())
    }

    pub(crate) fn index_summary(&self, native: String) -> String {
        use rust_i18n::t;
        if self.everything_roots().is_empty() {
            return native;
        }
        let drives = self
            .everything_roots()
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let external = t!("settings.everything_active", drives = drives);
        if self.everything_only() {
            return external.into_owned();
        }
        format!(
            "{}{}{}",
            t!("settings.arke_index", status = native),
            t!("ops.separator"),
            external
        )
    }

    pub(crate) fn local_search(cx: &App) -> Option<Arc<LocalSearch>> {
        Self::global(cx).and_then(|g| g.read(cx).service.clone())
    }

    /// Query in the background; `None` when there's no index yet. Names that match as typed
    /// come first (#396); similar ones (fuzzy) are looked for when `similar` asks, or when nothing
    /// matches as typed, and only if the query can have any ([`iq::has_similar`]). `best`: which
    /// `limit` of them, when more match.
    pub(crate) fn search(
        &self,
        query: String,
        limit: usize,
        similar: bool,
        best: BestBy,
        cx: &App,
    ) -> Option<Task<Option<Found>>> {
        let service = self.service.clone()?;
        let net: Vec<Arc<IndexService>> =
            self.net.iter().filter_map(|n| n.service.clone()).collect();
        let history = crate::search_history::SearchHistory::snapshot_for_search(cx);
        // Set when the returned task is dropped: the caller replaced it with a newer query, so
        // this one stops scanning instead of finishing for nobody.
        let cancel = Arc::new(AtomicBool::new(false));
        // Its own thread rather than the executor's pool: reading visited items from disk blocks.
        let (tx, rx) = flume::bounded(1);
        let flag = Arc::clone(&cancel);
        crate::explorer::spawn_thread("global-search", move || {
            if let Some(found) = query_indexes(
                &Indexes {
                    local: &service,
                    net: &net,
                    history,
                },
                &query,
                limit,
                Some(similar),
                best,
                flag.as_ref(),
            ) {
                let _ = tx.send(found);
            }
        });
        Some(cx.background_executor().spawn(async move {
            let _cancel_on_drop = CancelOnDrop(cancel);
            rx.recv_async().await.ok().filter(Found::current)
        }))
    }

    /// Install or remove the background service (Windows: UAC's prompt, Linux: `pkexec`'s).
    /// Restarts indexing afterwards to use (or stop using) the journal.
    pub(crate) fn set_service(&mut self, install: bool, cx: &mut Context<Self>) {
        // It installs into Program Files and the service list; a portable copy writes nothing
        // outside its folder (#345).
        if self.service_busy || crate::paths::is_portable() || service_from_config() {
            return;
        }
        // Single binary: the service is `arke --indexd …` (Windows copies it to Program Files on
        // install; Linux uses a package's program where it is, copies another).
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        self.service_busy = true;
        cx.notify();
        let (tx, rx) = flume::bounded::<bool>(1);
        crate::explorer::spawn_thread("index-service-setup", move || {
            let args = if install {
                let Some(user) = crate::platform::sys::search_service_user() else {
                    let _ = tx.send(false);
                    return;
                };
                format!("--indexd install --user {user}")
            } else {
                "--indexd uninstall".to_string()
            };
            let ok = match crate::platform::sys::run_elevated(&exe, &args) {
                Ok(0) => true,
                Ok(code) => {
                    log::warn!(
                        "background service {} failed (exit code {code})",
                        if install { "install" } else { "removal" }
                    );
                    false
                }
                // e.g. the user declined UAC's or pkexec's prompt
                Err(err) => {
                    log::info!(
                        "background service {} not done: {err}",
                        if install { "install" } else { "removal" }
                    );
                    false
                }
            };
            let _ = tx.send(ok);
        });
        cx.spawn(async move |this, cx| {
            let ok = rx.recv_async().await.unwrap_or(false);
            let _ = this.update(cx, |this, cx| {
                this.service_busy = false;
                if ok && this.enabled {
                    // Restart: query the service and choose journal or watcher.
                    this.restart(false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Rewalk everything ("Rebuild").
    pub(crate) fn rebuild(&self) {
        if let Some(service) = &self.service {
            service.native.rebuild();
        }
    }

    /// Drives came, went or were unlocked: one the index had to be built without may be readable
    /// now. Looks in the background.
    pub(crate) fn drives_changed(&self) {
        if let Some(service) = &self.service {
            service.native.drives_changed();
        }
    }
}

/// Whether the system's configuration turns the service on or off, not Arke (NixOS): no install
/// or remove button, a line saying how instead. Looked at once.
pub(crate) fn service_from_config() -> bool {
    static FROM_CONFIG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FROM_CONFIG.get_or_init(crate::platform::sys::search_service_from_config)
}

/// The oldest service program that still does everything this Arke needs from it. The service
/// is a copy of `arke.exe` made at install, replaced only by an update that asks for
/// administrator approval, and the pipe protocol keeps working across versions (a new request an
/// old service doesn't know just makes Arke fall back, see `arke_indexd::proto`). So an Arke
/// update must not ask for that approval each time: raise this only in a release that changes
/// what the service does for the index (journal reading, MFT listing), never for other changes.
/// 0.12.0: cloud placeholder folders are listed from the MFT.
const MIN_SERVICE_VERSION: (u64, u64, u64) = (0, 12, 0);

/// `major.minor.patch` of a version text (`0.12.0`, `0.12.0-rc.1`, `0.12.0-nightly.20261201`); the
/// suffix is ignored: a pre-release of a version has what that version's changes brought.
fn version_core(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.trim().split('-').next()?.split('.');
    let mut next = || parts.next()?.parse::<u64>().ok();
    Some((next()?, next()?, next()?))
}

/// Whether an installed service program of this version serves this Arke: the same version, or
/// one from [`MIN_SERVICE_VERSION`] on.
fn service_adequate(installed: &str, this_arke: &str, minimum: (u64, u64, u64)) -> bool {
    if installed == this_arke {
        return true;
    }
    version_core(installed).is_some_and(|v| v >= minimum)
}

/// The installed service's version if it is too old for this Arke (`installed`: what its program
/// says; `None` when that can't be read, e.g. the file is gone, which an update repairs too).
fn service_outdated(installed: Option<String>) -> Option<String> {
    match installed {
        Some(v) if service_adequate(&v, crate::build_info::VERSION, MIN_SERVICE_VERSION) => None,
        Some(v) => {
            log::info!(
                "search service is version {v}, too old for Arke {}: Settings › Search offers to \
                 update it",
                crate::build_info::VERSION
            );
            Some(v)
        }
        None => {
            log::info!(
                "search service program has no readable version; Settings offers to update it"
            );
            Some(String::from("?"))
        }
    }
}

/// What a "this PC" query found: the names that match as typed and, when looked for, the similar
/// ones (fuzzy, the exact ones left out).
#[derive(Default)]
pub(crate) struct Found {
    pub(crate) exact: Vec<IndexHit>,
    /// `None` when similar names weren't looked for.
    pub(crate) similar: Option<Vec<IndexHit>>,
    pub(crate) incomplete: bool,
    retired: Arc<AtomicBool>,
}

impl Found {
    pub(crate) fn current(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
    }
}

/// What a query looks through: the local drives' index, the network locations', and what the
/// user visits (for ranking).
struct Indexes<'a> {
    local: &'a LocalSearch,
    net: &'a [Arc<IndexService>],
    history: Option<Arc<arke_core::frecency::FrecencySnapshot>>,
}

/// Runs one "this PC" query: the one both the search box ([`GlobalSearch::search`]) and the
/// integration API ([`search_published`]) use, so they find the same items in the same order.
/// `None` when `cancel` was set. Blocks: call it from a background thread.
fn query_indexes(
    indexes: &Indexes<'_>,
    query: &str,
    limit: usize,
    similar: Option<bool>,
    best: BestBy,
    cancel: &AtomicBool,
) -> Option<Found> {
    let Indexes {
        local: service,
        net,
        history,
    } = indexes;
    let signals = rank_signals(history.clone());
    let clock = crate::platform::sys::clock();
    // Top hits from each index, merged and ordered by match quality, then by what the user opens
    // and where it is (`arke_core::rank`); picked by date or size, only by that.
    let pass = |names: NameMatch| -> Option<(Vec<IndexHit>, bool)> {
        let wanted = Wanted { names, best };
        let (mut hits, incomplete) =
            service.search_until(query, clock, wanted, limit, false, &signals, cancel)?;
        for service in *net {
            hits.extend(service.search_until(query, clock, wanted, limit, false, cancel)?);
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        // Visited items the local index matched but didn't rank high enough to return. Not for
        // network locations: reading an item there can hang on a sleeping NAS.
        let extra = history
            .as_ref()
            .filter(|_| best == BestBy::Match)
            .map_or_else(Vec::new, |history| {
                service
                    .native
                    .frecent_hits(query, clock, names, false, history, FRECENT_MAX)
            });
        let parsed = iq::Query {
            names,
            best,
            ..iq::Query::parse(query, clock)
        };
        Some((
            arke_core::rank::merge(hits, extra, &parsed, &signals, limit),
            incomplete,
        ))
    };
    let (exact, mut incomplete) = pass(NameMatch::Exact)?;
    let wanted = similar.is_some_and(|explicit| explicit || (exact.is_empty() && !incomplete))
        && iq::has_similar(&iq::Query::parse(query, clock).text);
    let similar = if wanted {
        let (hits, partial) = pass(NameMatch::Similar)?;
        incomplete |= partial;
        Some(hits)
    } else {
        None
    };
    Some(Found {
        exact,
        similar,
        incomplete,
        retired: Arc::clone(&service.retired),
    })
}

/// Why [`search_published`] has nothing to search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NotSearchable {
    /// "This PC" search is off (or just switched on and not started).
    Off,
    /// The first index is still being built.
    Building,
    /// Stopped by the caller.
    Cancelled,
}

impl NotSearchable {
    /// English text for the integration API's error message.
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Off => "the computer index is off",
            Self::Building => "the computer index is still being built",
            Self::Cancelled => "the search was stopped",
        }
    }
}

/// The names of the whole computer matching `query`, from the indexes the app published
/// ([`indexed_tree`] reads them too): what the integration API (`api.rs`) answers `search` from,
/// on a thread that isn't the UI thread's and has no GPUI context. The best `limit` exact matches
/// in the order the This PC search lists them (similar names are left out). Blocks.
///
/// With them, how many items match in all: `None` when that can't be told (a query with a
/// folder's name in it that has more matches than asked for).
pub(crate) fn search_published(
    query: &str,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<(Vec<IndexHit>, Option<usize>), NotSearchable> {
    let local = LOCAL_SERVICE
        .read()
        .as_ref()
        .ok_or(NotSearchable::Off)?
        .upgrade()
        .ok_or(NotSearchable::Building)?;
    let net = NET_SERVICES.read().clone();
    published(
        &Indexes {
            local: &local,
            net: &net,
            history: crate::search_history::published_for_search(),
        },
        query,
        limit,
        cancel,
    )
}

fn published(
    indexes: &Indexes<'_>,
    query: &str,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<(Vec<IndexHit>, Option<usize>), NotSearchable> {
    let local = indexes.local;
    if cancel.load(Ordering::Relaxed) {
        return Err(NotSearchable::Cancelled);
    }
    let ready = if local.everything_roots().is_empty() {
        local.native.status().count.is_some()
    } else {
        local.native.all_ready()
    };
    if !local.current() || local.failed() || !ready {
        return Err(NotSearchable::Building);
    }
    // The index has names only: `content:` is left out, as in the search box.
    let query = iq::without_content(query);
    let query = query.trim();
    if query.is_empty() {
        return Ok((Vec::new(), Some(0)));
    }
    let found = query_indexes(indexes, query, limit + 1, None, BestBy::Match, cancel);
    if cancel.load(Ordering::Relaxed) {
        return Err(NotSearchable::Cancelled);
    }
    if !local.current() || local.failed() {
        return Err(NotSearchable::Building);
    }
    let found = found.ok_or(NotSearchable::Cancelled)?;
    let mut hits = found.exact;
    if !found.incomplete && hits.len() <= limit {
        let total = hits.len();
        return Ok((hits, Some(total)));
    }
    hits.truncate(limit);
    if !local.everything_roots().is_empty() {
        return Ok((hits, None));
    }
    let net = indexes.net;
    let clock = crate::platform::sys::clock();
    let total = net
        .iter()
        .map(|service| service.count_until(query, clock, NameMatch::Exact, false, cancel))
        .chain([local
            .native
            .count_until(query, clock, NameMatch::Exact, false, cancel)])
        .sum::<Option<usize>>();
    Ok((hits, total))
}

/// Sets the flag when dropped (a search task dropped before its result arrived).
pub(crate) struct CancelOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// This process's private memory in bytes, for the index services' merge log lines. The merge
/// looks at its memory here, so the resource counts are checked here too (`resource_growth.rs`).
fn private_bytes() -> Option<u64> {
    let _ = crate::resource_growth::check();
    crate::platform::sys::memory_use().map(|(_, _, _, private)| private)
}

/// The folders the local drives index leaves out by default, bound to this user's system folders,
/// less the ones added back in settings. None for the fake drives of tests (`real` false).
pub(crate) fn default_exclusions(
    real: bool,
    added_back: &[String],
) -> arke_core::index::DefaultExclusions {
    if !real {
        return arke_core::index::DefaultExclusions::default();
    }
    arke_core::index::DefaultExclusions::new(&known_folders(), added_back)
}

/// The folders the default exclusions are bound to: this user's system folders, and Arke's own
/// (settings, the log, caches, the index itself), which it writes to all the time while it runs.
/// The one place both the index and Settings › Search take them from.
pub(crate) fn known_folders() -> arke_core::index::KnownFolders {
    arke_core::index::KnownFolders::of_this_user(arke_platform::paths::own_dirs())
}

/// Options for the local drives index. Shared with `--bench index` (see `bench_index.rs`) so the
/// benchmark builds exactly what the app builds.
pub(crate) fn local_index_options(
    roots: Vec<PathBuf>,
    drives: Vec<RootDrive>,
    cache: Option<PathBuf>,
    journal: Option<Arc<dyn Journal>>,
    can_build: Arc<dyn Fn() -> bool + Send + Sync>,
    skip_build_dirs: bool,
    excluded: Vec<PathBuf>,
    defaults: arke_core::index::DefaultExclusions,
) -> IndexOptions {
    // Half the cores (max 8) so indexing doesn't saturate small machines. Drives with a seek
    // penalty get one thread each instead (`drives`, #1329).
    let threads =
        (std::thread::available_parallelism().map_or(4, std::num::NonZero::get) / 2).clamp(1, 8);
    IndexOptions {
        roots,
        drives,
        cache,
        threads,
        thread_init: Arc::new(crate::platform::sys::lower_io_priority),
        // An index under a day old is used as is, no rescan at startup (changes while closed wait
        // for the scheduled rebuild).
        refresh_after: std::time::Duration::from_hours(24),
        journal,
        can_build,
        skip_build_dirs,
        passive: false,
        excluded,
        defaults,
        max_items: None,
        incremental: false,
        private_bytes,
        searches: Arc::default(),
    }
}

/// The drive each of `roots` is on, for how a walk lists it (#1329): a drive that `seeks` says
/// is a hard disk is walked by one thread of its own, and the partitions of one physical disk
/// (`disk`: [`Shell::drive_key`]) one after the other; the others share the walk's threads.
/// Asks each drive once (no disk access, microseconds); background thread.
pub(crate) fn root_drives(
    roots: &[PathBuf],
    seeks: impl Fn(&std::path::Path) -> bool,
    disk: impl Fn(&std::path::Path) -> String,
) -> Vec<RootDrive> {
    roots
        .iter()
        .map(|root| {
            if seeks(root) {
                RootDrive::Seeking(disk(root))
            } else {
                RootDrive::Parallel
            }
        })
        .collect()
}

/// Drops the drives the user excluded in settings.
pub(crate) fn without_skipped(roots: Vec<PathBuf>, skipped: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .into_iter()
        .filter(|r| !skipped.iter().any(|s| arke_core::path::same(s, r)))
        .collect()
}

/// When a walk may run: real drives check system resources (defer under memory pressure or battery
/// saver); fake test drives always can.
fn can_build(real: bool) -> Arc<dyn Fn() -> bool + Send + Sync> {
    if real {
        Arc::new(crate::platform::sys::background_work_ok)
    } else {
        Arc::new(|| true)
    }
}

/// Whether the server is reachable (network locations; local is always reachable). Takes a few
/// seconds at most; call from a background thread.
fn reachable(root: &std::path::Path) -> bool {
    use arke_core::net::{NetProbe, Reach};
    let probe = crate::platform::sys::SystemNetProbe;
    let Some(server) = probe
        .unc(root)
        .and_then(|unc| arke_core::net::server_of(&unc))
    else {
        return true;
    };
    // A server the probe misjudged (#1161) is searched as Windows reaches it.
    !arke_core::net::probe_trusted(&server)
        || !matches!(probe.reach(&server), Reach::Down | Reach::NoSuchHost)
}

/// Cache file name of a network location's index. A mapped drive's name also covers the share it
/// points to (`target`), so remapping the letter to another share starts a new index instead of
/// using the old share's; a `\\server\share` location keeps the name it always had.
fn net_cache_name(root: &std::path::Path, target: Option<&std::path::Path>) -> String {
    let hash = match target.filter(|t| !arke_core::path::same(t, root)) {
        Some(target) => fnv(&PathBuf::from(format!(
            "{}|{}",
            root.display(),
            target.display()
        ))),
        None => fnv(root),
    };
    format!("index-net-{hash:016x}.bin")
}

/// Hash for network cache file names (FNV-1a, case-insensitive, stable across versions).
fn fnv(path: &std::path::Path) -> u64 {
    arke_core::hash::fnv1a(path.to_string_lossy().to_lowercase().as_bytes())
}

/// Network locations to index, each part of a share once: a mapped drive and the same
/// `\\server\share` (both added automatically when the share was opened both ways), or a folder
/// inside another location, would walk the same files twice and list them twice. The first of two
/// equal ones stays. `unc` gives where a mapped drive points.
fn one_walk_per_share(
    roots: Vec<PathBuf>,
    unc: impl Fn(&std::path::Path) -> Option<PathBuf>,
) -> Vec<PathBuf> {
    let keys: Vec<String> = roots
        .iter()
        .map(|root| arke_core::path::key(&unc(root).unwrap_or_else(|| root.clone())))
        .collect();
    let covered = |i: usize| {
        keys.iter().enumerate().any(|(j, other)| {
            j != i
                && if other == &keys[i] {
                    j < i
                } else {
                    arke_core::path::key_within(&keys[i], other)
                }
        })
    };
    roots
        .into_iter()
        .enumerate()
        .filter(|&(i, ref root)| {
            let keep = !covered(i);
            if !keep {
                log::info!(
                    "global search: {} is already indexed through another location",
                    root.display()
                );
            }
            keep
        })
        .map(|(_, root)| root)
        .collect()
}

/// Whether a local folder is in global search scope: `Some(true)` searched, `Some(false)` excluded
/// itself. `None` when not applicable (network, global search off, or a parent or whole drive
/// excluded; change it there or in settings). Reads settings only.
pub(crate) fn local_search_state(
    st: &crate::settings::Settings,
    path: &std::path::Path,
) -> Option<bool> {
    if !st.global_search || is_network_path(path) {
        return None;
    }
    let within = |root: &std::path::Path| arke_core::path::is_within(path, root);
    if st
        .search_excluded
        .iter()
        .any(|e| arke_core::path::same(e, path))
    {
        return Some(false);
    }
    let skipped = st.search_skipped_drives.iter().any(|d| within(d))
        || st.search_excluded.iter().any(|e| within(e));
    (!skipped).then_some(true)
}

/// Folder context menu "Exclude from this PC search" / "Include in this PC search". Removes the
/// exclusion when it's on this folder; an excluded parent can't be overridden here (use settings).
pub(crate) fn toggle_local_exclusion(path: PathBuf, cx: &mut App) {
    SettingsStore::global(cx).update(cx, |s, cx| {
        s.update(
            |st| {
                let before = st.search_excluded.len();
                st.search_excluded
                    .retain(|e| !arke_core::path::same(e, &path));
                if st.search_excluded.len() == before {
                    st.search_excluded.push(path);
                }
            },
            cx,
        );
    });
}

/// Roots of local fixed drives (no network or removable drives), each volume once: `subst`
/// drives and extra letters for an already listed volume are left out. Call from a background
/// thread.
pub(crate) fn local_drives(shell: &dyn Shell) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = shell
        .load_places()
        .into_iter()
        .filter(|p| matches!(p.kind, PlaceKind::Drive { remote: false, .. }))
        .map(|p| p.path)
        .filter(|p| {
            let fixed = shell.is_fixed_disk(p);
            if !fixed {
                log::info!(
                    "global search: {} is no fixed disk, not indexed",
                    p.display()
                );
            }
            fixed
        })
        .collect();
    // Fixed disks mounted where the sidebar lists none (`/home` on a partition of its own) are
    // part of this computer too.
    #[cfg(target_os = "linux")]
    let roots = {
        let mut roots = roots;
        let more = crate::platform::sys::unlisted_fixed_roots(&roots);
        roots.extend(more);
        roots
    };
    distinct_volumes(roots, |root| {
        drive_of(root)
            .and_then(crate::platform::sys::dos_device)
            .map(|device| DriveTarget::parse(&device))
    })
}

/// What a drive letter points at, from the DOS device table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DriveTarget {
    /// A volume (`\Device\HarddiskVolume3`).
    Volume(String),
    /// A folder on another drive (`subst S: C:\Users\me\Demo` maps S: to `\??\C:\Users\me\Demo`).
    Folder(PathBuf),
}

impl DriveTarget {
    pub(crate) fn parse(device: &str) -> Self {
        match device.strip_prefix(r"\??\") {
            Some(folder) => Self::Folder(PathBuf::from(folder)),
            None => Self::Volume(device.to_ascii_lowercase()),
        }
    }
}

/// Drive letter of a path (`C:\Users` to `C`).
fn drive_of(path: &std::path::Path) -> Option<char> {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(l) | Prefix::VerbatimDisk(l) => Some(char::from(l).to_ascii_uppercase()),
        _ => None,
    }
}

/// Drops roots that would index a volume a second time: a `subst` drive whose folder lies on
/// another root (followed through chained `subst`s), and a second letter for a volume already
/// listed. Roots whose target is unknown are kept.
pub(crate) fn distinct_volumes(
    roots: Vec<PathBuf>,
    target: impl Fn(&std::path::Path) -> Option<DriveTarget>,
) -> Vec<PathBuf> {
    let targets: Vec<Option<DriveTarget>> = roots.iter().map(|r| target(r)).collect();
    let folder_of = |letter: char| {
        roots.iter().zip(&targets).find_map(|(r, t)| match t {
            Some(DriveTarget::Folder(f)) if drive_of(r) == Some(letter) => Some(f.clone()),
            _ => None,
        })
    };
    // Where a subst folder really is: rewrite the drive while it is itself a subst drive.
    let resolve = |folder: &std::path::Path| {
        let mut folder = folder.to_path_buf();
        for _ in 0..8 {
            let Some(base) = drive_of(&folder).and_then(folder_of) else {
                break;
            };
            // Past `C:` and `\`.
            let rest: PathBuf = folder.components().skip(2).collect();
            folder = base.join(rest);
        }
        folder
    };
    let mut volumes: Vec<&str> = Vec::new();
    let mut kept = Vec::with_capacity(roots.len());
    for (root, t) in roots.iter().zip(&targets) {
        match t {
            Some(DriveTarget::Folder(folder)) => {
                let real = resolve(folder);
                let covered = roots.iter().zip(&targets).find(|(r, t)| {
                    !matches!(t, Some(DriveTarget::Folder(_)))
                        && arke_core::path::is_within(&real, r.as_path())
                });
                if let Some((other, _)) = covered {
                    log::info!(
                        "global search: {} is {} on {}, not indexed twice",
                        root.display(),
                        real.display(),
                        other.display()
                    );
                    continue;
                }
            }
            Some(DriveTarget::Volume(volume)) => {
                if volumes.contains(&volume.as_str()) {
                    log::info!(
                        "global search: {} is a volume already indexed, skipped",
                        root.display()
                    );
                    continue;
                }
                volumes.push(volume);
            }
            None => {}
        }
        kept.push(root.clone());
    }
    kept
}

/// `%LOCALAPPDATA%\Arke\index.bin` (string handling only).
pub(crate) fn default_cache_path() -> Option<PathBuf> {
    crate::paths::index_cache_file()
}

pub(crate) use crate::platform::sys::is_network_path;

/// Whether a network location is in "this PC" search: added explicitly, or (in auto mode) a mapped
/// drive or recent share (`shares`, the session's network list) that isn't excluded.
pub(crate) fn is_searched(
    st: &crate::settings::Settings,
    shares: &[PathBuf],
    path: &std::path::Path,
) -> bool {
    st.search_network.iter().any(|p| p == path)
        || (auto_covered(st, shares, path) && !st.search_network_excluded.iter().any(|p| p == path))
}

fn auto_covered(
    st: &crate::settings::Settings,
    shares: &[PathBuf],
    path: &std::path::Path,
) -> bool {
    st.auto_covers(
        path,
        &crate::platform::sys::network_drive_roots(),
        shares,
        network_target,
    )
}

/// Where a network location points (`\\server\share\...`), from Windows' own record; no network
/// access. What tells a mapped drive on a WebDAV server from one on a file server.
pub(crate) fn network_target(path: &std::path::Path) -> Option<PathBuf> {
    use arke_core::net::NetProbe as _;
    crate::platform::sys::SystemNetProbe.unc(path)
}

/// Add to or remove from "this PC" search (sidebar and folder context menus). Auto-added locations
/// use the exclusion list; adding also turns on global search.
pub(crate) fn toggle_network(path: PathBuf, cx: &mut App) {
    SettingsStore::global(cx).update(cx, |s, cx| {
        let shares = s.state.get().net_places.clone();
        s.update(
            |st| {
                let auto = auto_covered(st, &shares, &path);
                if is_searched(st, &shares, &path) {
                    st.search_network.retain(|p| *p != path);
                    if auto && !st.search_network_excluded.contains(&path) {
                        st.search_network_excluded.push(path);
                    }
                } else {
                    st.search_network_excluded.retain(|p| *p != path);
                    if !auto && !st.search_network.contains(&path) {
                        st.search_network.push(path);
                    }
                    st.global_search = true;
                }
            },
            cx,
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn external_only_queries_use_arke_ranking_and_never_count_unfiltered_rows() {
        let fs = arke_core::fake::FakeFs::new();
        let options = local_index_options(
            vec![],
            vec![],
            None,
            None,
            can_build(false),
            false,
            vec![],
            Default::default(),
        );
        let native = Arc::new(IndexSet::start(fs.clone(), options, || {}));
        let (tx, rx) = flume::bounded(1);
        let mut source = everything::Source::new(
            vec![r"C:\".into(), r"D:\".into()],
            fs,
            arke_core::dirsize::Profiles {
                dir: r"C:\Users".into(),
                mine: None,
            },
            Default::default(),
            tx,
        );
        source.query = |pattern, _, _, visit| {
            if pattern.contains("fail") {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            if pattern.contains("nothing") {
                return Ok(true);
            }
            for path in [r"C:\report.txt", r"D:\report.txt", r"D:\reXport.txt"] {
                if !visit(crate::platform::everything::Item {
                    path: path.into(),
                    is_dir: false,
                    size: Some(1),
                    modified: Some(std::time::UNIX_EPOCH),
                    attributes: Some(0),
                }) {
                    return Ok(false);
                }
            }
            Ok(!pattern.contains("partial"))
        };
        let local = LocalSearch {
            native,
            native_roots: vec![],
            retired: Arc::default(),
            external: Some(Arc::new(source)),
        };
        let mut history = arke_core::frecency::Frecency::default();
        for _ in 0..10 {
            history.record(std::path::Path::new(r"D:\report.txt"), false, 100);
        }
        let indexes = Indexes {
            local: &local,
            net: &[],
            history: Some(Arc::new(history.snapshot(100))),
        };
        let cancel = AtomicBool::new(false);
        assert!(local.native.status().count.is_none());
        let (hits, total) = published(&indexes, "report", 1, &cancel).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, PathBuf::from(r"D:\report.txt"));
        assert_eq!(total, None);
        assert!(crate::api::Found::indexed(hits, total).more);
        assert_eq!(
            published(&indexes, "report", 10, &cancel).unwrap().1,
            Some(2)
        );
        assert_eq!(
            published(&indexes, "nothing", 1, &cancel).unwrap().1,
            Some(0)
        );
        assert_eq!(published(&indexes, "partial", 10, &cancel).unwrap().1, None);
        let roots = vec![PathBuf::from(r"E:\")];
        let mut options = local_index_options(
            roots.clone(),
            Vec::new(),
            None,
            None,
            Arc::new(|| false),
            false,
            Vec::new(),
            Default::default(),
        );
        options.passive = true;
        let mixed = LocalSearch {
            native: Arc::new(IndexSet::start(
                arke_core::fake::FakeFs::new(),
                options,
                || {},
            )),
            native_roots: roots,
            retired: Arc::default(),
            external: local.external.clone(),
        };
        assert!(matches!(
            published(
                &Indexes {
                    local: &mixed,
                    net: &[],
                    history: None
                },
                "report",
                10,
                &cancel
            ),
            Err(NotSearchable::Building)
        ));
        let found =
            query_indexes(&indexes, "report", 10, Some(true), BestBy::Match, &cancel).unwrap();
        assert_eq!(found.exact.len(), 2);
        assert_eq!(
            found.similar.unwrap()[0].path,
            PathBuf::from(r"D:\reXport.txt")
        );
        let pending =
            query_indexes(&indexes, "partial", 10, Some(false), BestBy::Match, &cancel).unwrap();
        assert!(pending.incomplete && pending.similar.is_none());
        assert!(matches!(
            published(&indexes, "fail", 1, &AtomicBool::new(true)),
            Err(NotSearchable::Cancelled)
        ));
        assert!(rx.is_empty());
        assert!(matches!(
            published(&indexes, "fail", 1, &cancel),
            Err(NotSearchable::Building)
        ));
        assert_eq!(rx.len(), 1);
        local.retired.store(true, Ordering::Release);
        assert!(!pending.current());
    }
    #[cfg(windows)]
    #[test]
    #[ignore = "requires a loaded default Everything instance indexing this NTFS test folder"]
    fn live_everything_matches_and_excludes_a_renamed_file() {
        let temp = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = temp.path().join("ArkeProbe7G-report.txt");
        std::fs::write(&path, b"probe").unwrap();
        let cancel = AtomicBool::new(false);
        let root = path.ancestors().last().unwrap().to_path_buf();
        let letter = drive_of(&root).unwrap() as u8;
        assert_eq!(
            crate::platform::everything::indexed_drives(&[(letter, true)], &cancel).unwrap(),
            [letter]
        );
        let source = Arc::new(everything::Source::new(
            vec![root],
            Arc::new(arke_core::RealFs),
            crate::platform::sys::search_service_profiles().unwrap(),
            Default::default(),
            flume::bounded(1).0,
        ));
        let native = IndexSet::start(
            Arc::new(arke_core::RealFs),
            local_index_options(
                vec![],
                vec![],
                None,
                None,
                can_build(false),
                false,
                vec![],
                Default::default(),
            ),
            || {},
        );
        let local = LocalSearch {
            native: Arc::new(native),
            native_roots: vec![],
            retired: Arc::default(),
            external: Some(Arc::clone(&source)),
        };
        let indexes = Indexes {
            local: &local,
            net: &[],
            history: None,
        };
        let wait = |expected: Option<&std::path::Path>| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
            loop {
                let (hits, total) =
                    published(&indexes, "ArkeProbe7G ext:txt", 10, &cancel).unwrap();
                assert_eq!(total, Some(hits.len()));
                let mut here = hits.iter().filter(|h| h.path.parent() == Some(temp.path()));
                if here.next().map(|h| h.path.as_path()) == expected && here.next().is_none() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected indexed file after notification"
                );
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
        };
        wait(Some(&path));
        *source.rules.write() = Arc::new(arke_core::index::BuildRules {
            excluded: vec![temp.path().to_path_buf()],
            ..Default::default()
        });
        wait(None);
        *source.rules.write() = Arc::default();
        let renamed = temp.path().join("ArkeProbe7G-renamed.txt");
        std::fs::rename(path, &renamed).unwrap();
        wait(Some(&renamed));
    }

    #[cfg(windows)]
    #[test]
    fn only_verified_fixed_volumes_leave_the_native_set() {
        let roots = without_skipped(
            [r"C:\", r"D:\", r"E:\", r"F:\", r"G:\", r"H:\"]
                .map(PathBuf::from)
                .to_vec(),
            &[r"H:\".into()],
        );
        let (native, external) = partition(
            roots,
            |root| {
                Some(
                    match drive_of(root)? {
                        'C' | 'F' => "ntfs",
                        'D' => "ReFS",
                        'E' => "exFAT",
                        _ => return None,
                    }
                    .to_owned(),
                )
            },
            |letters| {
                assert_eq!(letters, [(b'C', true), (b'D', false), (b'F', true)]);
                Ok(vec![b'C', b'D'])
            },
        );
        assert_eq!(external, [PathBuf::from(r"C:\"), PathBuf::from(r"D:\")]);
        let options = local_index_options(
            native,
            vec![],
            None,
            None,
            can_build(false),
            false,
            vec![],
            Default::default(),
        );
        let set = IndexSet::start(arke_core::fake::FakeFs::new(), options, || {});
        assert_eq!(
            set.root_status()
                .into_iter()
                .map(|r| r.root)
                .collect::<Vec<_>>(),
            [r"E:\", r"F:\", r"G:\"].map(PathBuf::from)
        );
        let (native, external) = partition(
            external,
            |_| Some("NTFS".into()),
            |_| Err(std::io::ErrorKind::TimedOut.into()),
        );
        assert!(external.is_empty());
        assert_eq!(native.len(), 2);
    }

    /// The service is outdated when its program reports another version, or none at all.
    #[test]
    fn a_service_from_another_version_is_outdated() {
        assert_eq!(
            service_outdated(Some(crate::build_info::VERSION.to_owned())),
            None
        );
        assert_eq!(
            service_outdated(Some("0.0.1-test".to_owned())),
            Some("0.0.1-test".to_owned())
        );
        assert_eq!(service_outdated(None), Some("?".to_owned()));
    }

    /// An Arke update doesn't ask to update the service while the installed one is new enough.
    #[test]
    fn a_service_new_enough_is_not_outdated_after_an_arke_update() {
        let min = (0, 12, 0);
        assert!(service_adequate("0.12.0", "0.12.3", min));
        assert!(service_adequate("0.12.1", "0.13.0", min));
        assert!(service_adequate("0.12.0-rc.1", "0.12.2", min));
        assert!(service_adequate("0.13.0-nightly.20261201", "0.12.2", min));
        assert!(service_adequate("0.11.2", "0.11.2", min), "same version");
        assert!(!service_adequate("0.11.2", "0.12.0", min));
        assert!(!service_adequate("0.9.10", "0.12.0", min));
        assert!(!service_adequate("garbage", "0.12.0", min));
        assert!(!service_adequate("", "0.12.0", min));
    }
    use std::path::Path;

    /// #1329: hard disks are named by their physical disk, so two partitions of one disk walk
    /// one after the other; a drive without a seek penalty isn't asked which disk it is on.
    #[test]
    fn hard_disks_are_named_by_their_physical_disk() {
        let roots: Vec<PathBuf> = [r"C:\", r"D:\", r"E:\", r"F:\"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let seeks = |root: &Path| !root.starts_with(r"C:\");
        let disk = |root: &Path| {
            assert!(!root.starts_with(r"C:\"), "the SSD isn't asked");
            if root.starts_with(r"F:\") {
                "disk2".to_owned()
            } else {
                "disk1".to_owned()
            }
        };
        assert_eq!(
            root_drives(&roots, seeks, disk),
            [
                RootDrive::Parallel,
                RootDrive::Seeking("disk1".into()),
                RootDrive::Seeking("disk1".into()),
                RootDrive::Seeking("disk2".into()),
            ]
        );
    }

    /// A drive letter mapped to another share gets another cache (its old index is another
    /// share's); a `\\server\share` location keeps the name it always had.
    #[test]
    fn a_remapped_drive_letter_gets_its_own_cache() {
        let p = PathBuf::from;
        let x = p(r"X:\");
        let first = net_cache_name(&x, Some(&p(r"\\10.0.0.1\dad")));
        assert_ne!(first, net_cache_name(&x, Some(&p(r"\\10.0.0.2\other"))));
        assert_eq!(first, net_cache_name(&x, Some(&p(r"\\10.0.0.1\DAD"))));
        let share = p(r"\\nas\share");
        assert_eq!(
            net_cache_name(&share, Some(&share)),
            format!("index-net-{:016x}.bin", fnv(&share))
        );
    }

    /// A share opened both through its mapped drive and as `\\server\share` (both added
    /// automatically) is walked once; so is a folder inside another location.
    #[test]
    #[cfg_attr(not(windows), ignore = "UNC paths")]
    fn each_share_is_indexed_once() {
        let p = PathBuf::from;
        let unc = |root: &Path| {
            root.to_string_lossy()
                .starts_with("X:")
                .then(|| p(r"\\10.0.0.1\dad"))
        };
        let roots = vec![
            p(r"X:\"),
            p(r"\\10.0.0.1\DAD"),
            p(r"\\10.0.0.1\dad\Projects"),
            p(r"\\nas\other"),
            p(r"\\nas\other\"),
            p(r"\\nas\other2"),
        ];
        assert_eq!(
            one_walk_per_share(roots, unc),
            [p(r"X:\"), p(r"\\nas\other"), p(r"\\nas\other2")]
        );
        // A folder listed before its share still goes: the share covers it.
        assert_eq!(
            one_walk_per_share(vec![p(r"\\nas\s\sub"), p(r"\\nas\s")], |_| None),
            [p(r"\\nas\s")]
        );
    }

    #[test]
    #[cfg_attr(not(windows), ignore = "Windows folder names ignore case")]
    fn local_folders_can_be_excluded_only_where_they_were_excluded() {
        let p = PathBuf::from;
        let mut st = crate::settings::Settings {
            global_search: true,
            search_excluded: vec![p(r"C:\Games")],
            search_skipped_drives: vec![p(r"D:\")],
            ..crate::settings::Settings::default()
        };
        assert_eq!(local_search_state(&st, Path::new(r"C:\Work")), Some(true));
        assert_eq!(local_search_state(&st, Path::new(r"c:\games")), Some(false));
        // Parent excluded or whole drive not indexed: can't change it here.
        assert_eq!(local_search_state(&st, Path::new(r"C:\Games\Steam")), None);
        assert_eq!(local_search_state(&st, Path::new(r"D:\Media")), None);
        assert_eq!(
            local_search_state(&st, Path::new(r"C:\GamesBackup")),
            Some(true)
        );
        st.global_search = false;
        assert_eq!(local_search_state(&st, Path::new(r"C:\Work")), None);
        assert!(arke_core::path::same(
            Path::new(r"C:\Games\"),
            Path::new(r"c:\GAMES")
        ));
    }

    /// A `subst` drive is a folder of another drive, and a volume can have more than one letter:
    /// each volume is indexed once (a `subst` drive used to be walked a second time).
    #[test]
    #[cfg_attr(not(windows), ignore = "Windows drive letters")]
    fn each_volume_is_indexed_once() {
        let p = PathBuf::from;
        let table = |root: &Path| {
            let device = match root.to_str()? {
                r"C:\" => r"\Device\HarddiskVolume3",
                r"D:\" => r"\Device\HarddiskVolume5",
                // Same volume as D: under a second letter.
                r"E:\" => r"\Device\HARDDISKVOLUME5",
                r"S:\" => r"\??\C:\Users\me\AppData\Local\Temp\Arke Demo",
                // subst of a subst: still on C:.
                r"T:\" => r"\??\S:\nested",
                // subst of a folder on a drive that isn't indexed (skipped in settings).
                r"U:\" => r"\??\F:\Media",
                _ => return None,
            };
            Some(DriveTarget::parse(device))
        };
        let roots = ["C:\\", "D:\\", "E:\\", "S:\\", "T:\\", "U:\\", "V:\\"].map(p);
        assert_eq!(
            distinct_volumes(roots.to_vec(), table),
            ["C:\\", "D:\\", "U:\\", "V:\\"].map(p),
            "S: and T: are folders on C:, E: is D: again; U: and the unknown V: stay"
        );
        // Order doesn't matter: a subst drive listed before its drive is still dropped.
        assert_eq!(
            distinct_volumes(["S:\\", "C:\\"].map(p).to_vec(), table),
            [p("C:\\")]
        );
        assert_eq!(
            DriveTarget::parse(r"\??\C:\Users"),
            DriveTarget::Folder(p(r"C:\Users"))
        );
    }

    /// The real DOS device table: a fixed drive maps to a volume device, never to a folder.
    #[test]
    #[cfg_attr(not(windows), ignore = "the DOS device table is Windows only")]
    fn the_system_drive_is_a_volume() {
        let device = crate::platform::sys::dos_device('C').expect("C: exists");
        assert!(
            matches!(DriveTarget::parse(&device), DriveTarget::Volume(v) if v.starts_with(r"\device\")),
            "{device}"
        );
    }
}
