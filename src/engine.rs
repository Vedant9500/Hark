use crate::config::ConfigStore;
use crate::providers::apps::AppProvider;
use crate::providers::calc::CalcProvider;
use crate::providers::define::DefineProvider;
use crate::providers::files::{FileProvider, IndexProgress};
use crate::providers::translate::TranslateProvider;
use crate::providers::web::WebProvider;
use crate::providers::{Action, ResultKind, SearchResult};
use crate::typos::TypoStore;
use crate::usage::UsageStore;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct PeriodicRefresh {
    /// Sending stops the thread (wakes its 45m wait immediately).
    stop: std::sync::mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}

pub struct Engine {
    apps: Arc<AppProvider>,
    files: Arc<FileProvider>,
    calc: Arc<CalcProvider>,
    translate: Arc<TranslateProvider>,
    web: Arc<WebProvider>,
    define: Arc<DefineProvider>,
    usage: Arc<UsageStore>,
    typos: Arc<TypoStore>,
    config: Arc<ConfigStore>,
    /// Periodic refresh thread + stop signal (daemon only; None in headless).
    periodic: Mutex<Option<PeriodicRefresh>>,
}

impl Engine {
    /// Full daemon engine: warm apps/index on a bg thread + 45m periodic refresh.
    pub fn new() -> Self {
        let mut engine = Self::new_headless();
        engine.spawn_warm();
        engine.spawn_periodic_refresh();
        engine.spawn_net_prewarm();
        engine
    }

    /// CLI / bench: same providers, **no** eternal periodic thread.
    /// Still warms apps + index once on a background thread (needed for search).
    pub fn new_headless() -> Self {
        let config = Arc::new(ConfigStore::load());
        let usage = Arc::new(UsageStore::load());
        let typos = Arc::new(TypoStore::load());
        let apps = Arc::new(AppProvider::new_empty());
        let files = Arc::new(FileProvider::new_empty(config.clone(), usage.clone()));
        let calc = Arc::new(CalcProvider::new());
        let translate = Arc::new(TranslateProvider::new(config.clone()));
        let web = Arc::new(WebProvider::new(config.clone()));
        let define = Arc::new(DefineProvider::new(config.clone()));

        // Currency rates: use on-disk cache only at boot. Network fetch is deferred
        // until an FX conversion is actually requested (see FxStore::convert) so
        // idle daemons do not wake radios / burn CPU on curl.

        Self {
            apps,
            files,
            calc,
            translate,
            web,
            define,
            usage,
            typos,
            config,
            periodic: Mutex::new(None),
        }
    }

    /// One-shot warm (apps + file index). Used by headless CLI and daemon boot.
    pub fn spawn_warm(&self) {
        let apps_bg = self.apps.clone();
        let files_bg = self.files.clone();
        let excludes = self.config.snapshot().index.exclude.clone();
        thread::spawn(move || {
            apps_bg.reload(&excludes);
            files_bg.rebuild_index();
        });
    }

    /// One-shot DNS prewarm for define hosts (daemon only, never headless).
    ///
    /// The first `en.wikipedia.org` resolution in a fresh boot can stall
    /// ~5s (cold stub resolver), exceeding the 4s HTTP timeout — so the
    /// first define query always timed out and retried (~5.5s visible).
    /// Resolving once here, off the critical path, warms the shared system
    /// cache. DNS-only (a few UDP packets): no TCP/TLS, no HTTP, and the
    /// normal system resolver is used so VPN / split-DNS keeps working.
    /// Called from [`Engine::new`] only — CLI, bench, and tests never pay it.
    pub fn spawn_net_prewarm(&self) {
        thread::spawn(|| {
            use std::net::ToSocketAddrs;
            for host in [
                "en.wikipedia.org",
                "api.duckduckgo.com",
                "upload.wikimedia.org",
                "thumb.wikimedia.org",
            ] {
                let _ = format!("{host}:443").to_socket_addrs().map(|it| it.count());
            }
        });
    }

    /// Long-lived 45m apps reload + files `ensure_fresh` (daemon only).
    ///
    /// Content cadence (W1 decision, docs/cold-start-plan.md): the tick
    /// interval (45 min) is longer than `INDEX_TTL_SECS` (30 min), so every
    /// tick finds the meta TTL expired and `ensure_fresh` runs the full
    /// metadata walk (~43–51 ms for ~6.9k items on the reference box) — that
    /// walk *is* how new/removed files are discovered. The config fingerprint
    /// cannot skip it: it covers roots/depth/excludes only, never content, and
    /// only spares walks on *earlier* wakes while the TTL is still fresh.
    /// Accepted as-is (~0.1% duty cycle; new files surface within ≤45 min).
    ///
    /// Battery note: the thread sleeps in a channel `recv_timeout`, so it only
    /// wakes the process once per 45 min, and the walk runs off the UI thread
    /// (`build_lock` serializes it; the UI only pays the final index swap).
    /// The thread is stoppable via [`Engine::shutdown_periodic_refresh`] (also
    /// called on `Drop`) so in-process `Engine::new()` tests never leak it.
    pub fn spawn_periodic_refresh(&mut self) {
        let files_periodic = self.files.clone();
        let apps_periodic = self.apps.clone();
        let config_periodic = self.config.clone();
        let (stop, rx) = std::sync::mpsc::channel::<()>();
        let thread = thread::spawn(move || loop {
            match rx.recv_timeout(Duration::from_secs(45 * 60)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let excludes = config_periodic.snapshot().index.exclude.clone();
                    apps_periodic.reload(&excludes);
                    files_periodic.rebuild_index();
                }
            }
        });
        *self.periodic.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(PeriodicRefresh { stop, thread });
    }

    /// Stop the periodic refresh thread and join it (wakes its 45m wait).
    pub fn shutdown_periodic_refresh(&self) {
        if let Some(p) = self
            .periodic
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = p.stop.send(());
            let _ = p.thread.join();
        }
    }

    /// Graceful shutdown for signal handling (audit P2 lifecycle): stop the
    /// background refresh and flush learned state so SIGTERM/SIGINT lose
    /// nothing and leave no stale socket behind (the caller removes it).
    pub fn shutdown_graceful(&self) {
        self.shutdown_periodic_refresh();
        self.usage.flush();
        self.typos.flush();
    }

    pub fn config(&self) -> Arc<ConfigStore> {
        self.config.clone()
    }

    /// Installed GUI apps for Settings pickers (excludes terminal-only).
    pub fn list_apps_for_picker(&self) -> Vec<crate::providers::apps::AppPickEntry> {
        self.apps.list_for_picker()
    }

    /// Friendly name for a stored desktop id, if resolvable.
    pub fn app_display_name(&self, desktop_id: &str) -> Option<String> {
        self.apps.display_name_for_desktop_id(desktop_id)
    }

    pub fn index_progress(&self) -> IndexProgress {
        self.files.index_progress()
    }

    /// Rescan `.desktop` files. Cheap (~ms) and safe on the UI thread.
    pub fn reload_apps(&self) {
        let excludes = self.config.snapshot().index.exclude.clone();
        self.apps.reload(&excludes);
    }

    /// Always off the UI thread.
    pub fn force_reindex(&self) {
        let files = self.files.clone();
        let apps = self.apps.clone();
        let excludes = self.config.snapshot().index.exclude.clone();
        thread::spawn(move || {
            // New installs often land while the daemon is already running;
            // reindex should pick up apps too, not only files.
            apps.reload(&excludes);
            files.force_rebuild();
        });
    }

    /// Blocking rebuild for `hark --bench` only (not used by UI).
    #[cfg(feature = "bench")]
    pub fn bench_force_reindex_blocking(&self) {
        self.files.force_rebuild();
    }

    #[cfg(feature = "bench")]
    pub fn index_cache_bytes(&self) -> Option<u64> {
        crate::providers::files::cache_bytes_on_disk()
    }

    /// Loaded desktop app count (for `hark --bench` readiness).
    #[cfg(feature = "bench")]
    pub fn apps_len(&self) -> usize {
        self.apps.len()
    }

    /// Isolated provider search — index only (no live deep / live cache).
    #[cfg(feature = "bench")]
    pub fn search_files_index_only(&self, query: &str) -> Vec<SearchResult> {
        use crate::providers::files::DeepMode;
        self.files.search_with(query, true, DeepMode::Skip)
    }

    pub fn format_index_status(&self) -> String {
        let p = self.index_progress();
        if p.running {
            format!("Indexing… {} files", format_int(p.count))
        } else if p.capped {
            if p.capped_by_deep {
                format!(
                    "Index: {} items · cap hit by deep roots (max {}; pin fewer deep folders)",
                    format_int(p.count),
                    format_int(p.max)
                )
            } else {
                format!(
                    "Index: {} items · cap reached (max {})",
                    format_int(p.count),
                    format_int(p.max)
                )
            }
        } else {
            format!("Index: {} items · done", format_int(p.count))
        }
    }

    pub fn search(&self, query: &str) -> Vec<SearchResult> {
        let q = query.trim();
        if q.is_empty() {
            return self.empty_results();
        }

        // Forced web (`? foo`, `g foo`, `wiki foo`): explicit user intent —
        // owns the query like translate does, skipping local providers.
        // `wiki foo` is also a define lookup: with define on it answers
        // inline (article + image) instead of opening a browser search.
        let define_owns = self.define.is_enabled() && self.define.should_handle(q);
        if !define_owns {
            if let Some(row) = self.web.forced(q) {
                return vec![row];
            }
        }

        let mut results = Vec::new();

        let q_ascii = q.is_ascii();
        let matches_cmd = if q_ascii {
            let mut buf = [0u8; 32];
            let len = q.len().min(32);
            let q_lower_bytes = &mut buf[..len];
            q_lower_bytes.copy_from_slice(&q.as_bytes()[..len]);
            q_lower_bytes.make_ascii_lowercase();
            let q_lower = std::str::from_utf8(q_lower_bytes).unwrap_or("");
            "settings".starts_with(q_lower)
                || "preferences".starts_with(q_lower)
                || "index".starts_with(q_lower)
                || q_lower == "config"
        } else {
            let ql = q.to_lowercase();
            "settings".starts_with(&ql)
                || "preferences".starts_with(&ql)
                || "index".starts_with(&ql)
                || ql == "config"
        };
        if matches_cmd {
            results.push(SearchResult {
                id: "cmd:settings".into(),
                title: "Hark Settings".into(),
                subtitle: "Indexing · mounts · excludes".into(),
                kind: ResultKind::Command,
                score: 20_000,
                icon: Some("preferences-system".into()),
                action: Action::OpenSettings,
                conversion: None,
                matched: None,
            });
        }

        let calc = self.calc.search(q);
        let calc_hit = calc
            .iter()
            .any(|r| matches!(r.kind, ResultKind::Calc | ResultKind::Conversion));
        results.extend(calc);

        // Define: explicit question intent wins over translate auto-detect
        // (translating "what does 你好 mean" as a sentence is nonsense;
        // defining 你好 is the ask). Any define row owns the query.
        let mut force_define = false;
        if !calc_hit && self.define.is_enabled() && self.define.should_handle(q) {
            let def = self.define.search(q);
            force_define = !def.is_empty();
            results.extend(def);
        }

        // Translate: only when enabled. Disabled → zero I/O / no background work.
        let mut force_translate = false;
        if !calc_hit
            && !force_define
            && self.translate.is_enabled()
            && self.translate.should_handle(q)
        {
            let tr = self.translate.search(q);
            // Any translate row (success or soft-fail) owns the query.
            force_translate = !tr.is_empty();
            results.extend(tr);
        }

        let force_files = is_force_files_query(q, &self.files);

        // Skip apps when calc already answered (unless path/file/glob).
        // UI path: DeepMode::Skip — live deep runs async via `search_files_deep`.
        use crate::providers::files::DeepMode;
        if force_files {
            // Path/glob queries: files only (no Chrome for `*.md`).
            results.extend(self.files.search_with(q, true, DeepMode::Skip));
        } else if force_translate || force_define {
            // Strong translation / definition hit — do not mix in apps/files noise.
        } else if !calc_hit {
            let mut apps = self.apps.search(q);
            // Query length policy (audit P3): character count, stated once.
            // Single characters skip fuzzy noise on both sides but still
            // serve exact/prefix indexed names and globs.
            let qlen = q.chars().count();
            if qlen < 2 {
                apps.retain(|r| r.score >= 30_000);
            }
            let any_apps = !apps.is_empty();
            results.extend(apps);
            if qlen >= 2 {
                // Files are always searched alongside apps: they compete in
                // the same score sort below. Skipping files whenever some
                // app prefix-matched made folders flicker in/out as typing
                // flipped that condition (`l` → LiNN, `li` → gone (a
                // LibreOffice prefix), `lin` → back).
                if any_apps {
                    // Apps already useful — name-only files (no path fuzzy).
                    results.extend(self.files.search_with(q, false, DeepMode::Skip));
                } else {
                    // No apps — full file search including fuzzy.
                    results.extend(self.files.search_with(q, true, DeepMode::Skip));
                }
            } else if !force_translate {
                // Single char: exact/prefix file names only, no path fuzzy.
                results.extend(self.files.search_with(q, false, DeepMode::Skip));
            }
        }

        // Exact/prefix path names beat weak app fuzzy (e.g. "glassbox" folder vs
        // Flatseal/Chrome letter soup). Drop apps that only fuzzy-matched.
        let strong_path = results
            .iter()
            .any(|r| matches!(r.kind, ResultKind::Folder | ResultKind::File) && r.score >= 30_000);
        if strong_path {
            results.retain(|r| r.kind != ResultKind::App || r.score >= 15_000);
        }

        // Same-name app/file collisions (WhatsApp app vs `whatsapp/`): tie
        // the app to the file's score so path boosts can't beat it by
        // default. Frecency (added next) then decides between them, and
        // the kind tie-break in the sort puts the app first at equal usage.
        lift_same_named_apps(&mut results);

        // One guard for the whole boost loop (audit P3): per-result `boost()`
        // took ~45 read guards per keystroke.
        let boosts = {
            let ids: Vec<&str> = results
                .iter()
                .filter(|r| {
                    !matches!(
                        r.kind,
                        ResultKind::Calc
                            | ResultKind::Conversion
                            | ResultKind::Command
                            | ResultKind::Define
                    )
                })
                .map(|r| r.id.as_str())
                .collect();
            self.usage.boost_many(&ids)
        };
        for (r, b) in results
            .iter_mut()
            .filter(|r| {
                !matches!(
                    r.kind,
                    ResultKind::Calc
                        | ResultKind::Conversion
                        | ResultKind::Command
                        | ResultKind::Define
                )
            })
            .zip(boosts)
        {
            // Saturating: a tampered usage.json count can boost to
            // i64::MAX; a plain += overflows and (panic=abort) kills
            // the daemon on the next keystroke.
            r.score = r.score.saturating_add(b);
        }

        // Personal typo aliases (v1/v2): boost or inject the learned target.
        if !force_files && !force_translate && !force_define && !calc_hit {
            self.apply_typo_alias(q, &mut results);
        }

        // Dedup by id in-place (first occurrence wins). Clones ≤25 small
        // id Strings per keystroke — unavoidable with `retain` borrow rules.
        let mut seen = std::collections::HashSet::with_capacity(results.len());
        results.retain(|r| seen.insert(r.id.clone()));

        // Score first so exact folder/file (50k+) outranks weak apps. Kind only
        // breaks ties (app named X still preferred over folder X at equal score).
        results.sort_unstable_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| kind_rank(a.kind).cmp(&kind_rank(b.kind)))
                .then_with(|| a.title.cmp(&b.title))
        });
        results.truncate(25);
        // Web fallback: last row (or only row) for free-text queries with no
        // local owner. Appended after truncate so it always survives; local
        // rows shrink to 24 to keep the 25-row cap.
        if let Some(row) = self.web_fallback_row(
            q,
            matches_cmd,
            calc_hit,
            force_translate,
            force_define,
            force_files,
        ) {
            if results.len() >= 25 {
                results.truncate(24);
            }
            results.push(row);
        }
        results
    }

    /// Last-row web fallback, or `None` when another provider owns the query.
    /// Pure + cheap (no I/O): path/glob, calc, translate, define, and the
    /// Settings command never get a web row; single chars skip it as noise.
    fn web_fallback_row(
        &self,
        q: &str,
        matches_cmd: bool,
        calc_hit: bool,
        force_translate: bool,
        force_define: bool,
        force_files: bool,
    ) -> Option<SearchResult> {
        if matches_cmd || calc_hit || force_translate || force_define || force_files {
            return None;
        }
        if q.chars().count() < 2 {
            return None;
        }
        self.web.fallback(q)
    }

    fn empty_results(&self) -> Vec<SearchResult> {
        let mut results = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // Prefer apps first (no FS). Paths use a single metadata syscall and a
        // hard cap so empty-open never hammers the disk with 20× exists/is_dir.
        const MAX_PATH_RESOLVES: usize = 8;
        let mut path_resolves = 0usize;

        for (id, score) in self.usage.top(20) {
            if id.starts_with("path:") {
                if path_resolves >= MAX_PATH_RESOLVES {
                    continue;
                }
                path_resolves += 1;
            }
            if let Some(mut r) = self.resolve_id(&id) {
                // Saturating for the same poisoned-usage reason as above.
                r.score = 50_000_i64.saturating_add(score);
                if seen.insert(r.id.clone()) {
                    results.push(r);
                }
            }
        }

        // Fill with apps (batched boost: one guard for up to 40 lookups).
        if results.len() < 15 {
            let apps = self.apps.all_results(40);
            let boosts = {
                let ids: Vec<&str> = apps.iter().map(|a| a.id.as_str()).collect();
                self.usage.boost_many(&ids)
            };
            for (mut app, b) in apps.into_iter().zip(boosts) {
                if seen.insert(app.id.clone()) {
                    app.score = 1_000_i64.saturating_add(b);
                    results.push(app);
                }
                if results.len() >= 15 {
                    break;
                }
            }
        }

        results.sort_unstable_by_key(|b| std::cmp::Reverse(b.score));
        results.truncate(15);
        results
    }

    fn resolve_id(&self, id: &str) -> Option<SearchResult> {
        if let Some(path) = id.strip_prefix("path:") {
            return self.files.resolve_path(&PathBuf::from(path));
        }
        if id.starts_with("app:") {
            // Exact desktop id lookup — never run fuzzy search on empty-state resolve.
            return self.apps.resolve_id(id);
        }
        None
    }

    pub fn execute(&self, action: &Action) -> ExecuteOutcome {
        match action {
            Action::LaunchApp { exec, terminal, .. } => {
                match crate::providers::apps::launch_app(exec, *terminal) {
                    Ok(()) => ExecuteOutcome::Launched,
                    Err(err) => {
                        eprintln!("hark: launch failed: {err}");
                        ExecuteOutcome::Failed(err.to_string())
                    }
                }
            }
            Action::OpenPath(path) => {
                // Promote project roots off the UI thread (marker walks are FS-heavy).
                self.schedule_auto_promote_deep_root(path);
                let cfg = self.config.snapshot();
                match crate::providers::files::open_path_with(path, Some(&cfg.open_with)) {
                    Ok(()) => ExecuteOutcome::Launched,
                    Err(err) => {
                        eprintln!("hark: open failed: {err}");
                        ExecuteOutcome::Failed(err.to_string())
                    }
                }
            }
            Action::OpenTerminal(path) => match crate::providers::files::open_terminal_at(path) {
                Ok(()) => ExecuteOutcome::Launched,
                Err(err) => {
                    eprintln!("hark: open terminal failed: {err}");
                    ExecuteOutcome::Failed(err.to_string())
                }
            },
            Action::Copy(text) => match copy_to_clipboard(text) {
                Ok(()) => ExecuteOutcome::Launched,
                Err(err) => {
                    eprintln!("hark: copy failed: {err}");
                    ExecuteOutcome::Failed(err.to_string())
                }
            },
            Action::SetQuery(q) => ExecuteOutcome::SetQuery(q.clone()),
            Action::OpenSettings => ExecuteOutcome::OpenSettings,
            Action::OpenUrl(url) => match crate::providers::web::open_url(url) {
                Ok(()) => ExecuteOutcome::Launched,
                Err(err) => {
                    eprintln!("hark: open URL failed: {err}");
                    ExecuteOutcome::Failed(err)
                }
            },
            Action::RevealPath(path) => {
                match crate::providers::files::reveal_in_file_manager(path) {
                    Ok(()) => ExecuteOutcome::Launched,
                    Err(msg) => {
                        eprintln!("hark: reveal failed: {msg}");
                        ExecuteOutcome::Failed(msg)
                    }
                }
            }
            Action::TrashPath(path) => match crate::providers::files::trash_path(path) {
                Ok(()) => {
                    // Drop the path from the in-memory index + hot set now
                    // (audit P3); the periodic rebuild is too far out and the
                    // live cache alone doesn't cover phase-1 index hits.
                    self.files.forget_path(path);
                    ExecuteOutcome::Refresh
                }
                Err(err) => {
                    eprintln!("hark: trash failed: {err}");
                    ExecuteOutcome::Failed(err)
                }
            },
            Action::OpenWith(path) => ExecuteOutcome::OpenWith(path.clone()),
            Action::TogglePreview => ExecuteOutcome::TogglePreview,
        }
    }

    /// Secondary actions for the action panel (`Ctrl+K`).
    pub fn secondary_actions(&self, item: &SearchResult) -> Vec<crate::providers::ActionSpec> {
        crate::providers::secondary_actions(item)
    }

    /// Open terminal at selected result (folder, or parent of file).
    pub fn open_terminal_for(&self, item: &SearchResult) -> bool {
        let path = match &item.action {
            Action::OpenPath(p) | Action::OpenTerminal(p) => p.clone(),
            _ => return false,
        };
        self.execute(&Action::OpenTerminal(path));
        self.record_usage(&item.id);
        true
    }

    pub fn record_usage(&self, id: &str) {
        self.usage.record(id);
        if id.starts_with("path:") {
            self.files.note_usage_changed();
        }
    }

    /// Learn personal typo aliases from a launch (v1 final query + v2 session).
    pub fn learn_typos(
        &self,
        final_query: &str,
        recent_queries: &[String],
        result_id: &str,
        result_title: &str,
    ) {
        self.typos
            .learn_from_launch(final_query, recent_queries, result_id, result_title);
    }

    /// Settings: learned typo aliases (strongest first).
    pub fn list_typo_aliases(&self) -> Vec<crate::typos::TypoAlias> {
        self.typos.list()
    }

    pub fn remove_typo_alias(&self, alias: &str) -> bool {
        self.typos.remove(alias)
    }

    pub fn clear_typo_aliases(&self) {
        self.typos.clear_all();
    }

    /// Manual alias from Settings. `target` is an app name, desktop id, or path.
    pub fn add_typo_alias(&self, alias: &str, target: &str) -> Result<String, String> {
        let (id, label) = self.resolve_alias_target(target)?;
        // Resolve-check the final id too: pins must reference live results,
        // never zombie ids (audit Pass 18).
        let files = &self.files;
        let apps = &self.apps;
        self.typos.set_manual(alias, &id, |candidate| {
            if let Some(path) = candidate.strip_prefix("path:") {
                return files.resolve_path(&PathBuf::from(path)).is_some();
            }
            apps.resolve_id(candidate).is_some()
        })?;
        Ok(label)
    }

    fn resolve_alias_target(&self, target: &str) -> Result<(String, String), String> {
        let t = target.trim();
        if t.is_empty() {
            return Err("Enter an app name or file path".into());
        }
        // Explicit ids
        if t.starts_with("app:") || t.starts_with("path:") {
            if let Some(r) = self.resolve_id(t) {
                return Ok((r.id, r.title));
            }
            return Err("Unknown result id".into());
        }
        // Path-shaped
        let path = crate::providers::files::expand_user_path(t);
        if path.exists() {
            let id = format!("path:{}", path.display());
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(t)
                .to_string();
            return Ok((id, name));
        }
        // App by name / desktop id
        // Prefer exact desktop id without app: prefix
        if let Some(r) = self.apps.resolve_id(&format!("app:{t}")) {
            return Ok((r.id, r.title));
        }
        if let Some(r) = self.apps.resolve_id(&format!("app:{t}.desktop")) {
            return Ok((r.id, r.title));
        }
        let hits = self.apps.search(t);
        // Exact name first
        if let Some(r) = hits.iter().find(|r| r.title.eq_ignore_ascii_case(t)) {
            return Ok((r.id.clone(), r.title.clone()));
        }
        // Strong prefix / high score
        if let Some(r) = hits.iter().find(|r| r.score >= 15_000) {
            return Ok((r.id.clone(), r.title.clone()));
        }
        if let Some(r) = hits.into_iter().next() {
            return Ok((r.id, r.title));
        }
        Err(format!("No app or path matching “{t}”"))
    }

    /// Friendly label for a stored result id (Settings list).
    pub fn result_display_name(&self, id: &str) -> String {
        if let Some(r) = self.resolve_id(id) {
            return r.title;
        }
        if let Some(rest) = id.strip_prefix("app:") {
            return rest.trim_end_matches(".desktop").to_string();
        }
        if let Some(rest) = id.strip_prefix("path:") {
            return std::path::Path::new(rest)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(rest)
                .to_string();
        }
        id.to_string()
    }

    /// Boost / inject a learned alias target for `query`.
    fn apply_typo_alias(&self, query: &str, results: &mut Vec<SearchResult>) {
        let Some((id, boost)) = self.typos.lookup(query) else {
            return;
        };
        if let Some(r) = results.iter_mut().find(|r| r.id == id) {
            // Cap the combined personal boost below the exact-match band: a
            // 30k prefix + 18k alias + ~2.4k usage would otherwise outrank a
            // 50k exact hit the user can never reclaim (audit P3). Exact
            // matches (already ≥50k) are never demoted by this clamp.
            let base = r.score;
            r.score = base.saturating_add(boost);
            if base < 50_000 {
                r.score = r.score.min(49_999);
            }
            self.typos.note_resolve(query, true);
            return;
        }
        // Not in the current hit list — inject so the personal match still appears.
        if let Some(mut r) = self.resolve_id(&id) {
            r.score = crate::typos::inject_floor().saturating_add(boost);
            r.score = r.score.saturating_add(self.usage.boost(&r.id));
            // Same exact-band ceiling as the present-in-results path above.
            r.score = r.score.min(49_999);
            self.typos.note_resolve(query, true);
            results.push(r);
        } else {
            // Dead target (renamed/unmounted): counted toward auto-removal
            // so it stops costing a resolve per keystroke (audit P3).
            self.typos.note_resolve(query, false);
        }
    }

    /// Isolated provider search (for `hark --bench` only).
    #[cfg(feature = "bench")]
    pub fn search_apps_only(&self, query: &str) -> Vec<SearchResult> {
        self.apps.search(query)
    }

    /// Async deep walk (worker thread). Larger budget than sync; fills live cache.
    pub fn search_files_deep(&self, query: &str) -> Vec<SearchResult> {
        use crate::providers::files::DeepMode;
        self.files.search_with(query, true, DeepMode::Async)
    }

    /// Blocking network translate for worker threads only (never call on GTK main).
    pub fn search_translate_network(&self, query: &str) -> Vec<SearchResult> {
        if !self.translate.is_enabled() {
            return Vec::new();
        }
        self.translate.search_network(query)
    }

    /// Whether UI should schedule async translate (enabled + needs network).
    pub fn should_translate_network(&self, query: &str) -> bool {
        self.translate.is_enabled() && self.translate.needs_network(query)
    }

    /// Whether this query is a translate candidate (UI gates / diagnostics).
    #[allow(dead_code)]
    pub fn translate_should_handle(&self, query: &str) -> bool {
        self.translate.is_enabled() && self.translate.should_handle(query)
    }

    /// Auto-detect translate (no forced `tr` prefix) — use longer debounce.
    pub fn translate_is_auto_query(&self, query: &str) -> bool {
        self.translate.is_enabled() && self.translate.is_auto_query(query)
    }

    /// Whether the UI should schedule an async define fetch (enabled + needs network).
    pub fn should_define_network(&self, query: &str) -> bool {
        self.define.is_enabled() && self.define.needs_network(query)
    }

    /// Whether this query is a define candidate (UI gates: translate
    /// suppression, mode icon).
    pub fn define_should_handle(&self, query: &str) -> bool {
        self.define.is_enabled() && self.define.should_handle(query)
    }

    /// Blocking network define for worker threads only (never call on GTK main).
    pub fn search_define_network(&self, query: &str) -> Vec<SearchResult> {
        if !self.define.is_enabled() {
            return Vec::new();
        }
        self.define.search_network(query)
    }

    /// Whether the UI should schedule an async deep walk for this query.
    pub fn should_deep_search(&self, query: &str, current: &[SearchResult]) -> bool {
        // Translate owns CJK / `tr ` queries — never deep-walk those (was a major stutter).
        if self.translate.is_enabled() && self.translate.should_handle(query) {
            return false;
        }
        // Forced web (`? foo`, `g foo`) owns the query — no local walk.
        if crate::providers::web::is_force_web_query(query) {
            return false;
        }
        // Define owns question queries — never deep-walk those either.
        if self.define.is_enabled() && self.define.should_handle(query) {
            return false;
        }
        // Calc/conversion already answered (battery, math, `now`, …) and Engine::search
        // skipped the file index for this query — don't bury it under a deep walk.
        let calc_hit = current
            .iter()
            .any(|r| matches!(r.kind, ResultKind::Calc | ResultKind::Conversion));
        if calc_hit {
            let force_files = is_force_files_query(query, &self.files);
            if !force_files {
                return false;
            }
        }
        // Files provider only uses score / scope-hint ids; pass mixed results
        // (no clone of file/folder rows).
        self.files.should_deep_search(query, current)
    }

    /// Pin a folder as a deep root (always indexed to depth 6). Triggers reindex.
    /// Cap is small — deep roots are intentional project pins, not an open-ended list.
    /// Refuses `$HOME`, `/`, and other overly broad roots (see `is_forbidden_deep_root`).
    /// Returns Ok(canonical path) on add, Err(reason) for UI feedback instead of
    /// silent no-ops (settings audit D2).
    pub fn promote_deep_root(&self, path: &std::path::Path) -> Result<String, String> {
        const MAX_DEEP_ROOTS: usize = 32;
        // Prefer absolute path so config is stable across shells.
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        // Canonicalize when possible so `/home/foo/../foo` matches home checks.
        let abs = abs.canonicalize().unwrap_or(abs);
        if crate::config::is_forbidden_deep_root(&abs, &crate::config::discover_mounts()) {
            return Err("Too broad — pin a project subfolder instead".into());
        }
        let s = abs.to_string_lossy().to_string();
        if s.is_empty() {
            return Err("Enter a folder path".into());
        }
        if self
            .config
            .snapshot()
            .index
            .deep_roots
            .iter()
            .any(|x| x == &s)
        {
            return Err("Already pinned".into());
        }
        let mut changed = false;
        self.config.update(|c| {
            if c.index.deep_roots.iter().any(|x| x == &s) {
                return;
            }
            c.index.deep_roots.push(s.clone());
            // Drop oldest pins if over cap (keep most recent).
            if c.index.deep_roots.len() > MAX_DEEP_ROOTS {
                let drop_n = c.index.deep_roots.len() - MAX_DEEP_ROOTS;
                c.index.deep_roots.drain(0..drop_n);
            }
            changed = true;
        });
        if changed {
            self.force_reindex();
            Ok(s)
        } else {
            Err("Already pinned".into())
        }
    }

    /// Remove a pinned deep root.
    pub fn remove_deep_root(&self, path: &str) {
        let mut changed = false;
        self.config.update(|c| {
            let before = c.index.deep_roots.len();
            c.index.deep_roots.retain(|x| x != path);
            changed = c.index.deep_roots.len() != before;
        });
        if changed {
            self.force_reindex();
        }
    }

    /// Isolated provider search (for `hark --bench` only).
    #[cfg(feature = "bench")]
    pub fn search_calc_only(&self, query: &str) -> Vec<SearchResult> {
        self.calc.search(query)
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown_periodic_refresh();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecuteOutcome {
    Launched,
    OpenSettings,
    /// Soft completion — keep window open and replace the search query.
    SetQuery(String),
    /// Keep the launcher open and re-run the current search (e.g. after trash).
    Refresh,
    /// Action did not complete; keep the launcher open and show the message.
    Failed(String),
    /// Show system Open With dialog for this path (UI-owned).
    OpenWith(std::path::PathBuf),
    /// Toggle media preview panel (UI-owned).
    TogglePreview,
}

impl Engine {
    /// Cheap UI-thread gate, then FS marker walk + promote on a background thread.
    fn schedule_auto_promote_deep_root(&self, path: &std::path::Path) {
        // Already covered by a pinned deep root — nothing to do.
        if path_under_any_deep_root(path, &self.config.snapshot().index.deep_roots) {
            return;
        }
        let path = path.to_path_buf();
        let config = self.config.clone();
        let files = self.files.clone();
        let apps = self.apps.clone();
        thread::spawn(move || {
            auto_promote_deep_root(&config, &files, &apps, &path);
        });
    }
}

/// True when `path` is equal to or nested under any configured deep root.
fn path_under_any_deep_root(path: &std::path::Path, deep_roots: &[String]) -> bool {
    for r in deep_roots {
        let root = std::path::Path::new(r);
        if root.as_os_str().is_empty() {
            continue;
        }
        if path == root || path.starts_with(root) {
            return true;
        }
    }
    false
}

/// When the user opens a file deeper than the global index depth, promote a
/// nearby project root so future deep walks prefer it. Never writes live hits
/// into the persistent index — only pins a folder as a deep root.
///
/// Never promotes `$HOME` / `/` even if a stray `package.json` (etc.) sits there.
/// Runs on a worker thread — do not call from the GTK main loop.
fn auto_promote_deep_root(
    config: &ConfigStore,
    files: &FileProvider,
    apps: &AppProvider,
    path: &std::path::Path,
) {
    // Prefer the directory containing the file; if already a dir, use it.
    // Use symlink_metadata once instead of is_dir() (which may stat again).
    let start = match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => path.to_path_buf(),
        Ok(_) | Err(_) => match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => return,
        },
    };

    // Re-check after the open path may have raced with a settings change.
    if path_under_any_deep_root(path, &config.snapshot().index.deep_roots) {
        return;
    }

    // Walk up a few levels looking for a project marker.
    const MARKERS: &[&str] = &[
        ".git",
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
        "CMakeLists.txt",
        "Makefile",
        "meson.build",
    ];
    // Walk up a few levels looking for a project marker. Mounts resolved
    // once (audit P3) — the per-level check below must not re-discover.
    let mounts = crate::config::discover_mounts();
    let mut cur = start;
    for _ in 0..6 {
        // Stop before promoting home / filesystem root even if they have markers.
        if crate::config::is_forbidden_deep_root(&cur, &mounts) {
            break;
        }
        for m in MARKERS {
            if cur.join(m).try_exists().unwrap_or(false) {
                promote_deep_root_arcs(config, files, apps, &cur);
                return;
            }
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p.to_path_buf(),
            _ => break,
        }
    }
}

/// Same as [`Engine::promote_deep_root`] but for background threads (owned Arcs).
fn promote_deep_root_arcs(
    config: &ConfigStore,
    files: &FileProvider,
    apps: &AppProvider,
    path: &std::path::Path,
) {
    const MAX_DEEP_ROOTS: usize = 32;
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let abs = abs.canonicalize().unwrap_or(abs);
    if crate::config::is_forbidden_deep_root(&abs, &crate::config::discover_mounts()) {
        return;
    }
    let s = abs.to_string_lossy().to_string();
    if s.is_empty() {
        return;
    }
    let mut changed = false;
    config.update(|c| {
        if c.index.deep_roots.iter().any(|x| x == &s) {
            return;
        }
        c.index.deep_roots.push(s);
        if c.index.deep_roots.len() > MAX_DEEP_ROOTS {
            let drop_n = c.index.deep_roots.len() - MAX_DEEP_ROOTS;
            c.index.deep_roots.drain(0..drop_n);
        }
        changed = true;
    });
    if changed {
        // Match Engine::force_reindex — off UI by construction here.
        let excludes = config.snapshot().index.exclude.clone();
        apps.reload(&excludes);
        files.force_rebuild();
    }
}

#[cfg(test)]
mod deep_root_tests {
    use super::path_under_any_deep_root;
    use crate::config::is_forbidden_deep_root;
    use std::path::Path;

    #[test]
    fn forbids_slash_and_home() {
        let mounts = crate::config::discover_mounts();
        assert!(is_forbidden_deep_root(Path::new("/"), &mounts));
        if let Some(home) = dirs::home_dir() {
            assert!(is_forbidden_deep_root(&home, &mounts));
        }
    }

    #[test]
    fn allows_project_subdir() {
        if let Some(home) = dirs::home_dir() {
            let project = home.join("hark");
            assert!(!is_forbidden_deep_root(
                &project,
                &crate::config::discover_mounts()
            ));
        }
    }

    #[test]
    fn under_deep_root_prefix() {
        let roots = vec!["/home/u/proj".into(), "/mnt/d/code".into()];
        assert!(path_under_any_deep_root(
            Path::new("/home/u/proj/src/main.rs"),
            &roots
        ));
        assert!(path_under_any_deep_root(Path::new("/home/u/proj"), &roots));
        assert!(!path_under_any_deep_root(
            Path::new("/home/u/other/file"),
            &roots
        ));
    }
}

/// Path / file-forced queries: case-insensitive `f`/`file`/`folder` prefixes,
/// absolute/home/dot paths, globs, and scoped (`name in folder`) forms.
fn is_force_files_query(q: &str, files: &FileProvider) -> bool {
    let t = q.trim_start();
    if t.is_empty() {
        return false;
    }
    // Path-shaped (keep case: `/`, `~/`, `./`, `.ext` / `.hidden`).
    if t.starts_with('/') || t.starts_with("~/") || t.starts_with("./") || t.starts_with('.') {
        return true;
    }
    // Prefix modes: `f foo`, `File foo`, `FOLDER bar` (ASCII-insensitive).
    if let Some(rest) = crate::providers::files::strip_force_files_prefix(t) {
        // Bare `f` / `file` / `folder` still count as force (browse mode).
        let _ = rest;
        return true;
    }
    if crate::providers::files::is_path_glob_query(t) {
        return true;
    }
    // `name in scope` (incl. bare folder scopes known to the index).
    files.is_scoped_query(t)
}

/// Lift each app to the best score of any file/folder sharing its title
/// (case-insensitive). Apps score flat bands (exact 50k, prefix 30k+) while
/// files stack path boosts (dir/depth/high-value/mount ≈ up to 13k) on the
/// same band, so a same-named file always outranked the app regardless of
/// launch history. Tying the scores here — before the frecency boost is
/// added — makes usage decide the collision, with the sort's kind
/// tie-break preferring the app when usage is equal. Different-named
/// results are untouched (a prefix folder still beats an unrelated prefix
/// app on its path boosts, as before).
fn lift_same_named_apps(results: &mut [SearchResult]) {
    use std::collections::HashMap;
    let mut file_best: HashMap<String, i64> = HashMap::new();
    for r in results.iter() {
        if matches!(r.kind, ResultKind::File | ResultKind::Folder) {
            let best = file_best.entry(r.title.to_lowercase()).or_insert(i64::MIN);
            *best = (*best).max(r.score);
        }
    }
    if file_best.is_empty() {
        return;
    }
    for r in results.iter_mut() {
        if r.kind == ResultKind::App {
            if let Some(best) = file_best.get(&r.title.to_lowercase()) {
                if *best > r.score {
                    r.score = *best;
                }
            }
        }
    }
}

fn kind_rank(k: ResultKind) -> u8 {
    match k {
        ResultKind::Calc | ResultKind::Conversion => 0,
        ResultKind::Define => 1,
        ResultKind::Command => 2,
        ResultKind::App => 3,
        ResultKind::Folder => 4,
        ResultKind::File => 5,
        ResultKind::Web => 6,
    }
}

fn format_int(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let commas = (len.saturating_sub(1)) / 3;
    if commas == 0 {
        return s;
    }
    let mut out = Vec::with_capacity(len + commas);
    let rem = len % 3;
    let first_group = if rem == 0 { 3 } else { rem };
    out.extend_from_slice(&bytes[..first_group]);
    for chunk in bytes[first_group..].chunks_exact(3) {
        out.push(b',');
        out.extend_from_slice(chunk);
    }
    // Safety: only ASCII digits and commas are written.
    unsafe { String::from_utf8_unchecked(out) }
}

fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    for (prog, extra) in [
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
    ] {
        if let Ok(mut child) = Command::new(prog).args(extra).stdin(Stdio::piped()).spawn() {
            let write_res = if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes())
            } else {
                Ok(())
            };
            let status = child.wait();
            if write_res.is_ok() && status.map(|s| s.success()).unwrap_or(false) {
                return Ok(());
            }
        }
    }
    Err("no clipboard tool available (wl-copy / xclip not found)".into())
}

#[cfg(test)]
mod force_files_tests {
    use crate::providers::files::strip_force_files_prefix;

    #[test]
    fn prefix_case_insensitive() {
        assert!(strip_force_files_prefix("f doc").is_some());
        assert!(strip_force_files_prefix("F doc").is_some());
        assert!(strip_force_files_prefix("File doc").is_some());
        assert!(strip_force_files_prefix("FILE doc").is_some());
        assert!(strip_force_files_prefix("folder x").is_some());
        assert!(strip_force_files_prefix("Folder x").is_some());
        // Must not steal normal app names.
        assert!(strip_force_files_prefix("firefox").is_none());
        assert!(strip_force_files_prefix("files").is_none());
        assert!(strip_force_files_prefix("folderish").is_none());
    }
}

#[cfg(test)]
mod engine_search_tests {
    use super::*;
    use crate::config::{ConfigStore, HarkConfig};
    use crate::providers::apps::AppProvider;
    use crate::providers::files::FileProvider;
    use crate::providers::{Action, ResultKind};
    use std::path::PathBuf;

    /// Hermetic Engine: in-memory config (translate + web disabled), injected
    /// app list, seeded in-memory file index, empty usage/typos. No disk
    /// scans, no cache writes, no network, no periodic thread.
    /// T1 ranking-matrix testbed.
    struct TestEngine {
        engine: Engine,
    }

    fn base_config() -> HarkConfig {
        let mut cfg = HarkConfig::default();
        // Translate + web + define are on by default; disable for deterministic ranking.
        cfg.translate.enabled = false;
        cfg.web.enabled = false;
        cfg.define.enabled = false;
        cfg.index.include_home = false;
        cfg.index.extra_roots.clear();
        cfg
    }

    /// Build an engine with the given apps and files.
    fn build_engine(apps: &[(&str, &str)], files: &[(&str, bool)]) -> TestEngine {
        // In-memory config: no temp dir to create or leak (config updates
        // from tests never touch disk).
        let cfg = Arc::new(ConfigStore::in_memory(base_config()));

        let usage = Arc::new(UsageStore::new_empty());
        let typos = Arc::new(TypoStore::new_empty());

        let app_provider = Arc::new(AppProvider::new_empty());
        app_provider.inject(apps);

        let file_provider = Arc::new(FileProvider::new_empty(cfg.clone(), usage.clone()));
        let file_paths: Vec<(PathBuf, bool)> = files
            .iter()
            .map(|(name, is_dir)| (PathBuf::from(name), *is_dir))
            .collect();
        file_provider.seed_index(&file_paths);

        let engine = Engine {
            apps: app_provider,
            files: file_provider,
            calc: Arc::new(CalcProvider::new()),
            translate: Arc::new(TranslateProvider::new(cfg.clone())),
            web: Arc::new(crate::providers::web::WebProvider::new(cfg.clone())),
            define: Arc::new(crate::providers::define::DefineProvider::new(cfg.clone())),
            usage,
            typos,
            config: cfg,
            periodic: Mutex::new(None),
        };
        TestEngine { engine }
    }

    fn titles(results: &[SearchResult]) -> Vec<&str> {
        results.iter().map(|r| r.title.as_str()).collect()
    }

    fn first_kind(results: &[SearchResult]) -> Option<ResultKind> {
        results.first().map(|r| r.kind)
    }

    fn has_app(results: &[SearchResult], title: &str) -> bool {
        results
            .iter()
            .any(|r| r.kind == ResultKind::App && r.title == title)
    }

    fn find<'a>(results: &'a [SearchResult], title: &str) -> Option<&'a SearchResult> {
        results.iter().find(|r| r.title == title)
    }

    #[test]
    fn single_char_query_serves_exact_only() {
        // Audit P3: single characters skip fuzzy noise on both sides but
        // still serve exact/prefix indexed names.
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[("a", false)]);
        let results = te.engine.search("a");
        assert!(
            results.iter().any(|r| r.title == "a"),
            "exact one-char file must surface: {:?}",
            results.iter().map(|r| &r.title).collect::<Vec<_>>()
        );
        assert!(
            !has_app(&results, "Firefox"),
            "single char must not fuzzy-match apps"
        );
    }

    #[test]
    fn settings_command_owns_query() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        let results = te.engine.search("settings");
        assert_eq!(first_kind(&results), Some(ResultKind::Command));
        assert!(matches!(results[0].action, Action::OpenSettings));
        // "preferences", "index" also map to Settings.
        assert_eq!(te.engine.search("preferences")[0].kind, ResultKind::Command);
    }

    #[test]
    fn calc_owns_query_and_skips_apps() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        let results = te.engine.search("2+2");
        assert_eq!(first_kind(&results), Some(ResultKind::Calc));
        assert!(
            !has_app(&results, "Firefox"),
            "apps must not mix into calc hits"
        );
    }

    #[test]
    fn math_units_and_timezone() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        // Units conversion (Conversion kind).
        let r = te.engine.search("5 km to miles");
        assert_eq!(first_kind(&r), Some(ResultKind::Conversion));
        // Datetime query (e.g. "now").
        let now = te.engine.search("now");
        assert_eq!(first_kind(&now), Some(ResultKind::Calc));
    }

    #[test]
    fn t0_unit_magnitude_and_duration_steal() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        fn no_calc(r: &[SearchResult]) -> bool {
            r.iter()
                .all(|x| !matches!(x.kind, ResultKind::Calc | ResultKind::Conversion))
        }
        fn calc_title(r: &[SearchResult]) -> String {
            r.first().map(|x| x.title.clone()).unwrap_or_default()
        }
        // Single-letter m/b/t are meters/bytes/tonnes, not magnitudes: unit
        // arithmetic returns real unit answers, never 5e7/3e6-style junk.
        assert_eq!(calc_title(&te.engine.search("100m / 2")), "50 m");
        assert_eq!(calc_title(&te.engine.search("1m * 3")), "3 m");
        assert_eq!(calc_title(&te.engine.search("100m + 5m")), "105 m");
        assert_eq!(calc_title(&te.engine.search("1b / 2")), "0.5 b");
        assert_eq!(calc_title(&te.engine.search("2t / 4")), "500 kg");
        // Bare `100m` (no arithmetic) still gets no calc answer.
        assert!(
            no_calc(&te.engine.search("100m")),
            "must not be 100 m from now"
        );
        // Unambiguous bare unit values render a base-value card.
        let r = te.engine.search("5km");
        assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{r:?}");
        assert!(
            r[0].conversion.is_some(),
            "5km must carry a conversion card"
        );
        // `50% of 1h 30min` → 45min, not a duration echo of "1h 30min".
        let r = te.engine.search("50% of 1h 30min");
        assert_eq!(calc_title(&r), "45min");
        assert!(r[0].conversion.is_some(), "must carry a conversion card");
        // `in 1h 30min` → future timestamp, not a duration card.
        let r = te.engine.search("in 1h 30min");
        assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{r:?}");
        // Magnitude words / k still work.
        let r = te.engine.search("2 million + 500k");
        assert_eq!(first_kind(&r), Some(ResultKind::Calc));
        let r = te.engine.search("10k * 3");
        assert_eq!(first_kind(&r), Some(ResultKind::Calc));
        // Duration math still works (duration provider owns time arithmetic).
        let r = te.engine.search("2h + 30m");
        assert_eq!(first_kind(&r), Some(ResultKind::Calc));
        assert_eq!(r[0].title, "2h 30min");
        // Unit math renders on the card (title = formatted result).
        let r = te.engine.search("200MB * 10");
        assert_eq!(r[0].title, "2 GB");
        let r = te.engine.search("200mb * 10");
        assert_eq!(r[0].title, "2 Gb");
        let r = te.engine.search("2km / 5");
        assert_eq!(r[0].title, "400 m");
        let r = te.engine.search("50% of 2h");
        assert_eq!(r[0].title, "1h");
    }

    #[test]
    fn tier1_math_natural_renders_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        let cases = ["50% of 100", "10% of 2k", "tip 15% on 2k", "0x1f", "0b1010"];
        for q in cases {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
            assert!(
                r[0].conversion.is_some(),
                "{q} must carry a conversion card"
            );
        }
    }

    #[test]
    fn tier2_datetime_renders_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        let cases = [
            "now",
            "utc",
            "tomorrow",
            "yesterday",
            "unix 1735000000",
            "1735000000",
            "to unix",
            "in 1h 30min",
            "1h 30min ago",
            "days until 2026-08-20",
            "2026-08-20",
            "15/08/2026",
            "week",
            "day of year",
            "day on 27 august 2026",
            "on 26 aug",
        ];
        for q in cases {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
            assert!(
                r[0].conversion.is_some(),
                "{q} must carry a conversion card"
            );
        }
    }

    #[test]
    fn tier2_financial_renders_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        for q in [
            "interest 1000 at 5% for 3 years",
            "20% off 500",
            "split 45 4",
            "gst 18% on 1000",
            "emi 500000 8% 5 years",
            "cagr 10000 to 20000 3 years",
            "72 at 8%",
            "100 to 150",
            "25/hr to annual",
            "60000/yr to hourly",
        ] {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
            assert!(
                r[0].conversion.is_some(),
                "{q} must carry a conversion card"
            );
        }
    }

    #[test]
    fn tier2_fuel_economy_renders_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        for q in [
            "12 km/l to mpg",
            "30 mpg to l/100km",
            "30 mpg to km/l",
            "7.84 l/100km to mpg",
        ] {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
            assert!(
                r[0].conversion.is_some(),
                "{q} must carry a conversion card"
            );
        }
    }

    #[test]
    fn tier2_cooking_renders_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        for q in [
            "100g flour in cups",
            "2 cups sugar in g",
            "1 stick butter",
            "double 2 cups flour",
            "scale 1.5x 200g rice",
            "4 servings to 8 2 cups rice",
            "fan 200c to conventional",
            "conventional 220 c to fan",
        ] {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
            assert!(
                r[0].conversion.is_some(),
                "{q} must carry a conversion card"
            );
        }
        // Volume↔volume conversions stay on the conversion provider.
        let r = te.engine.search("2 cups to ml");
        assert_eq!(first_kind(&r), Some(ResultKind::Conversion), "2 cups to ml");
    }

    #[test]
    fn tier2_home_defaults_render_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        // Slashed + abbreviated speed units with explicit targets.
        for q in ["36 kmph to m/s", "60 mph to km/h", "10 m/s to kph"] {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Conversion), "{q}");
        }
        // Bare temperature converts to the home default (region-independent:
        // F→C and C→F round-trip in every region).
        let r = te.engine.search("100f");
        assert_eq!(first_kind(&r), Some(ResultKind::Conversion), "100f");
        // Bare imperial renders home-aware via unitmath (`10miles` → km on
        // metric homes; kind stays Calc like all unitmath base cards).
        let r = te.engine.search("10miles");
        assert_eq!(first_kind(&r), Some(ResultKind::Calc), "10miles");
        assert!(r[0].conversion.is_some(), "10miles must carry a card");
        // Magnitude-suffixed amounts convert like finance.
        let r = te.engine.search("10k kg to lb");
        assert_eq!(first_kind(&r), Some(ResultKind::Conversion), "10k kg to lb");
        // Bare magnitudes still belong to math, not bare units.
        assert!(
            te.engine
                .search("10k")
                .iter()
                .all(|x| x.kind != ResultKind::Conversion),
            "10k must not produce a conversion card"
        );
    }

    #[test]
    fn tier2_quickwins_renders_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        for q in [
            "255 to hex",
            "ff to dec",
            "roman 1984",
            "bmi 180cm 75kg",
            "10000 steps in km",
            "dice",
            "roll d20",
            "coin",
            "uuid",
            "password 16",
            "wc hello world",
            "slug Hello World",
            "case snake Hello World",
            "age 1998-03-15",
            "1998-03-15 to 2026-08-15",
            "1998-03-15 to now",
        ] {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
            assert!(
                r[0].conversion.is_some(),
                "{q} must carry a conversion card"
            );
        }
    }

    #[test]
    fn tier2_quickwins_do_not_steal() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        // Base-conversion must not swallow unit / financial pairs.
        let r = te.engine.search("5 km to miles");
        assert_eq!(
            first_kind(&r),
            Some(ResultKind::Conversion),
            "unit conversion"
        );
        let r = te.engine.search("100 to 150");
        assert_eq!(first_kind(&r), Some(ResultKind::Calc), "pct change");
        assert_eq!(r[0].title, "+50%");
        // Pure-letter quickwins are exempt from the plain-text gate.
        for q in [
            "dice",
            "coin",
            "uuid",
            "wc hello world",
            "slug Hello World",
            "case snake x",
        ] {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
        }
    }

    #[test]
    fn tier3_battery_renders_cards() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        for q in ["battery", "bat", "power", "charging", "on battery"] {
            let r = te.engine.search(q);
            assert_eq!(first_kind(&r), Some(ResultKind::Calc), "{q}");
            assert!(
                r[0].conversion.is_some(),
                "{q} must carry a conversion card"
            );
        }
    }

    #[test]
    fn force_files_query_bypasses_apps() {
        let te = build_engine(
            &[("firefox.desktop", "Firefox")],
            &[("/home/u/doc.md", false), ("/home/u/proj", true)],
        );
        // Path-shaped query → files only.
        let results = te.engine.search("/home/u/doc");
        assert!(
            results.iter().all(|r| r.kind == ResultKind::File),
            "path query must not return apps: {results:?}"
        );
        // `f ` prefix → files only.
        let results = te.engine.search("f doc");
        assert!(
            results
                .iter()
                .all(|r| matches!(r.kind, ResultKind::File | ResultKind::Folder)),
            "f- prefix must return only file/folder: {results:?}"
        );
    }

    #[test]
    fn glob_query_files_only() {
        let te = build_engine(
            &[("firefox.desktop", "Firefox")],
            &[("/home/u/doc.md", false), ("/home/u/src/main.rs", false)],
        );
        let results = te.engine.search("*.md");
        assert!(
            results.iter().all(|r| r.kind == ResultKind::File),
            "glob must return files only: {results:?}"
        );
        assert!(titles(&results).contains(&"doc.md"));
    }

    #[test]
    fn strong_path_beats_weak_app() {
        // "glassbox" fuzzy-matches Firefox (s.score < 40? no) — use a name that
        // fuzzy-matches but has no prefix/contains band, e.g. "fixf" → Firefox.
        // An exact folder named "fixf" must outrank the weak fuzzy app.
        let te = build_engine(
            &[("firefox.desktop", "Firefox")],
            &[("/home/u/fixf", true), ("/home/u/fixf_notes.md", false)],
        );
        let results = te.engine.search("fixf");
        let folder = find(&results, "fixf");
        let firefox = find(&results, "Firefox");
        assert!(folder.is_some(), "folder must be present: {results:?}");
        if let (Some(f), Some(a)) = (folder, firefox) {
            assert!(
                f.score >= a.score,
                "exact folder should beat fuzzy app: {} vs {}",
                f.score,
                a.score
            );
        }
    }

    #[test]
    fn app_prefix_competes_with_files_by_score() {
        // Files are searched alongside a prefix-matching app and compete in
        // the same score sort (previously an app prefix suppressed files
        // entirely, making folders flicker with query length).
        let te = build_engine(
            &[("firefox.desktop", "Firefox")],
            &[
                ("/home/u/firefox.md", false),
                ("/home/u/firefox_backup", true),
                ("/home/u/xyz.txt", false),
            ],
        );
        let results = te.engine.search("firef");
        assert!(
            has_app(&results, "Firefox"),
            "prefix app must surface: {results:?}"
        );
        assert!(
            titles(&results).contains(&"firefox.md"),
            "prefix file must surface alongside the app: {results:?}"
        );
    }

    #[test]
    fn exact_app_and_folder_both_surface() {
        let te = build_engine(&[("brave.desktop", "Brave")], &[("/home/u/brave", true)]);
        let results = te.engine.search("brave");
        assert!(has_app(&results, "Brave"), "exact app: {results:?}");
        assert!(
            titles(&results).contains(&"brave"),
            "exact folder alongside app: {results:?}"
        );
    }

    #[test]
    fn same_named_app_beats_folder_when_neither_used() {
        // Regression: an exact file stacks path boosts (dir/depth/high-value/
        // slash-prefix, ~10k here) on the same 50k exact band an app gets
        // flat, so the folder always won a WhatsApp-style name collision.
        // Apps come first when usage is equal — at every typed length.
        let te = build_engine(
            &[("whatsapp.desktop", "WhatsApp")],
            &[("/home/u/whatsapp", true)],
        );
        for q in ["what", "whatsapp"] {
            let results = te.engine.search(q);
            assert_eq!(
                first_kind(&results),
                Some(ResultKind::App),
                "app must win the name collision for {q:?}: {results:?}"
            );
            assert!(
                titles(&results).contains(&"whatsapp"),
                "folder must still surface for {q:?}: {results:?}"
            );
        }
    }

    #[test]
    fn same_name_collision_follows_frequency() {
        // The more-often-opened side of a same-name pair wins, whichever
        // kind it is — path boosts must not outweigh actual usage.
        let te = build_engine(
            &[("whatsapp.desktop", "WhatsApp")],
            &[("/home/u/whatsapp", true)],
        );
        te.engine.record_usage("app:whatsapp.desktop");
        for _ in 0..3 {
            te.engine.record_usage("path:/home/u/whatsapp");
        }
        let results = te.engine.search("whatsapp");
        assert_eq!(
            first_kind(&results),
            Some(ResultKind::Folder),
            "more-used folder must outrank the app: {results:?}"
        );

        let te = build_engine(
            &[("whatsapp.desktop", "WhatsApp")],
            &[("/home/u/whatsapp", true)],
        );
        for _ in 0..3 {
            te.engine.record_usage("app:whatsapp.desktop");
        }
        te.engine.record_usage("path:/home/u/whatsapp");
        let results = te.engine.search("whatsapp");
        assert_eq!(
            first_kind(&results),
            Some(ResultKind::App),
            "more-used app must outrank the folder: {results:?}"
        );
    }

    #[test]
    fn used_app_beats_similarly_prefixed_mount_folder() {
        // Regression: `/mnt/windows_d/whatpulse` (count 1) outranked WhatsApp
        // (count 140) on `what`, and `/mnt/data/zcode-api` outranked Zed on `z`
        // because path boosts stacked ~10–13k above apps.
        let te = build_engine(
            &[
                ("whatsapp.desktop", "WhatsApp"),
                ("dev.zed.Zed.desktop", "Zed"),
            ],
            &[
                ("/mnt/windows_d/whatpulse", true),
                ("/mnt/data/zcode-api", true),
                ("/home/vedant/.config/zed", true),
            ],
        );
        te.engine.record_usage("app:whatsapp.desktop");
        for _ in 0..10 {
            te.engine.record_usage("app:dev.zed.Zed.desktop");
        }
        te.engine.record_usage("path:/mnt/data/zcode-api");

        let what = te.engine.search("what");
        assert_eq!(
            what.first().map(|r| r.title.as_str()),
            Some("WhatsApp"),
            "WhatsApp must beat unused /mnt/windows_d/whatpulse: {what:?}"
        );

        let z = te.engine.search("z");
        assert_eq!(
            z.first().map(|r| r.title.as_str()),
            Some("Zed"),
            "Zed must beat less-used /mnt/data/zcode-api: {z:?}"
        );

        let zed = te.engine.search("zed");
        assert_eq!(
            zed.first().map(|r| r.title.as_str()),
            Some("Zed"),
            "Zed must beat hidden ~/.config/zed: {zed:?}"
        );
    }

    #[test]
    fn short_query_top_hit_stable_across_lengths() {
        // Regression (LiNN): at `li` an unrelated app (LibreOffice) prefix-
        // matches and a heavily used app (Qt V4L2 test Utility) contains-
        // matches via "uti**li**ty". Neither may displace the prefix folder
        // at any typed length.
        let te = build_engine(
            &[
                ("libreoffice.desktop", "LibreOffice"),
                ("qv4l2.desktop", "Qt V4L2 test Utility"),
            ],
            &[("/mnt/data/LiNN", true)],
        );
        for _ in 0..400 {
            te.engine.record_usage("app:qv4l2.desktop");
        }
        for q in ["l", "li", "lin"] {
            let results = te.engine.search(q);
            assert_eq!(
                results.first().map(|r| r.title.as_str()),
                Some("LiNN"),
                "top hit for {q:?} must stay LiNN: {results:?}"
            );
        }
    }

    #[test]
    fn heavily_used_token_match_cannot_outrank_prefix_app() {
        // Regression (Zed vs Telegram): Zed matches `te` only via a keyword
        // token (band ~14k) but carries the highest launch count. The capped
        // frecency boost must not let it vault over Telegram's prefix band.
        let te = build_engine(
            &[
                ("org.telegram.desktop", "Telegram"),
                ("zed-texteditor.desktop", "Zed"),
            ],
            &[],
        );
        for _ in 0..400 {
            te.engine.record_usage("app:zed-texteditor.desktop");
        }
        for _ in 0..300 {
            te.engine.record_usage("app:org.telegram.desktop");
        }
        for q in ["t", "te"] {
            let results = te.engine.search(q);
            assert_eq!(
                results.first().map(|r| r.title.as_str()),
                Some("Telegram"),
                "top hit for {q:?} must stay Telegram: {results:?}"
            );
        }
    }

    #[test]
    fn usage_boost_lifts_frequently_opened() {
        let te = build_engine(
            &[("firefox.desktop", "Firefox"), ("chrome.desktop", "Chrome")],
            &[],
        );
        // Record usage for Firefox so its boost outranks Chrome.
        te.engine.record_usage("app:firefox.desktop");
        te.engine.record_usage("app:firefox.desktop");
        let results = te.engine.search("firefox");
        assert!(has_app(&results, "Firefox"));
    }

    #[test]
    fn typo_alias_injects_personal_target() {
        let te = build_engine(
            &[("firefox.desktop", "Firefox"), ("chrome.desktop", "Chrome")],
            &[],
        );
        // Learn alias "ff" → firefox.
        te.engine
            .learn_typos("ff", &["ff".to_string()], "app:firefox.desktop", "Firefox");
        let results = te.engine.search("ff");
        assert!(
            has_app(&results, "Firefox"),
            "typo alias must surface Firefox for ff: {results:?}"
        );
    }

    #[test]
    fn injected_alias_capped_below_exact_band() {
        // Regression: the inject path added the alias boost + (then
        // unbounded) usage frecency with no ceiling, so a heavily used
        // alias target could outrank a genuine exact match — the very
        // thing the present-in-results path already capped at 49,999.
        let te = build_engine(
            &[("firefox.desktop", "Firefox"), ("chrome.desktop", "Chrome")],
            &[],
        );
        te.engine
            .add_typo_alias("firefow", "Firefox")
            .expect("manual alias");
        for _ in 0..400 {
            te.engine.record_usage("app:firefox.desktop");
        }
        let results = te.engine.search("firefow");
        let injected = find(&results, "Firefox").expect("alias target injected");
        assert!(
            injected.score <= 49_999,
            "injected alias score {} must stay below the exact band",
            injected.score
        );
    }

    #[test]
    fn dedup_by_id_keeps_first() {
        let te = build_engine(
            &[("firefox.desktop", "Firefox")],
            &[("/home/u/firefox", true)],
        );
        let results = te.engine.search("firefox");
        // No duplicate ids (app:firefox.desktop vs path:/home/u/firefox differ, so
        // both should appear but no id may repeat).
        let mut ids = results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        assert_eq!(
            ids.len(),
            results.len(),
            "duplicate ids in results: {results:?}"
        );
    }

    #[test]
    fn web_fallback_disabled_in_ranking_testbed() {
        let te = build_engine(&[], &[]);
        let results = te.engine.search("what does SIMD mean");
        assert!(
            results.iter().all(|r| r.kind != ResultKind::Web),
            "web must stay off when disabled: {results:?}"
        );
    }

    #[test]
    fn web_fallback_is_last_row_for_unknown_query() {
        let te = build_engine(&[], &[]);
        te.engine.config().update(|c| c.web.enabled = true);
        let results = te.engine.search("what does SIMD mean");
        let last = results.last().expect("fallback row must exist");
        assert_eq!(last.kind, ResultKind::Web);
        assert!(last.title.contains("what does SIMD mean"), "{last:?}");
        match &last.action {
            Action::OpenUrl(u) => assert!(u.starts_with("https://www.google.com/"), "{u}"),
            _ => panic!("web row must carry OpenUrl: {last:?}"),
        }
    }

    #[test]
    fn web_fallback_survives_alongside_apps() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        te.engine.config().update(|c| c.web.enabled = true);
        let results = te.engine.search("firefox");
        assert_eq!(results.first().map(|r| r.kind), Some(ResultKind::App));
        assert_eq!(results.last().map(|r| r.kind), Some(ResultKind::Web));
        assert!(results.len() <= 25);
    }

    #[test]
    fn web_forced_prefix_owns_query() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        te.engine.config().update(|c| c.web.enabled = true);
        let results = te.engine.search("g hello world");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].kind, ResultKind::Web);
        match &results[0].action {
            Action::OpenUrl(u) => assert!(u.contains("hello%20world"), "{u}"),
            _ => panic!("forced web must carry OpenUrl"),
        }
        // Forced web skips the deep walk (owns the query like translate).
        assert!(!te.engine.should_deep_search("g hello world", &results));
    }

    #[test]
    fn web_skipped_for_paths_calc_commands_and_single_chars() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        te.engine.config().update(|c| c.web.enabled = true);
        for q in ["*.md", "2+2", "settings", "a"] {
            let results = te.engine.search(q);
            assert!(
                results.iter().all(|r| r.kind != ResultKind::Web),
                "no web row for {q:?}: {results:?}"
            );
        }
    }

    #[test]
    fn define_pending_owns_query_and_hides_web() {
        let te = build_engine(&[("firefox.desktop", "Firefox")], &[]);
        te.engine.config().update(|c| {
            c.define.enabled = true;
            c.web.enabled = true;
        });
        let results = te.engine.search("what does SIMD mean");
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].kind, ResultKind::Define);
        assert_eq!(results[0].title, "Defining…");
        assert!(crate::providers::define::is_pending_result(&results[0]));
        // Owned like translate: no deep walk, no web row.
        assert!(!te
            .engine
            .should_deep_search("what does SIMD mean", &results));
    }

    #[test]
    fn define_disabled_leaves_web_fallback() {
        let te = build_engine(&[], &[]);
        te.engine.config().update(|c| c.web.enabled = true);
        let results = te.engine.search("what does SIMD mean");
        assert!(results.iter().any(|r| r.kind == ResultKind::Web));
        assert!(results
            .iter()
            .all(|r| !crate::providers::define::is_pending_result(r)));
    }

    #[test]
    fn wiki_prefix_answers_inline_when_define_on() {
        let te = build_engine(&[], &[]);
        te.engine.config().update(|c| {
            c.define.enabled = true;
            c.web.enabled = true;
        });
        let q = "wiki hark engine wiki test term";
        let results = te.engine.search(q);
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(crate::providers::define::is_pending_result(&results[0]));
        assert!(te.engine.should_define_network(q));
        // Define off: `wiki X` is still a forced Wikipedia web search.
        te.engine.config().update(|c| c.define.enabled = false);
        let results = te.engine.search(q);
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].kind, ResultKind::Web);
        assert!(
            results[0].title.contains("Wikipedia"),
            "{}",
            results[0].title
        );
    }

    #[test]
    fn define_skipped_for_calc() {
        let te = build_engine(&[], &[]);
        te.engine.config().update(|c| c.define.enabled = true);
        let results = te.engine.search("2+2");
        assert!(results
            .iter()
            .all(|r| !crate::providers::define::is_pending_result(r)));
    }

    #[test]
    fn format_int_grouping() {
        assert_eq!(format_int(0), "0");
        assert_eq!(format_int(999), "999");
        assert_eq!(format_int(1000), "1,000");
        assert_eq!(format_int(12345), "12,345");
        assert_eq!(format_int(123456), "123,456");
        assert_eq!(format_int(1234567), "1,234,567");
    }

    #[test]
    fn results_are_sorted_desc_by_score() {
        let te = build_engine(
            &[("firefox.desktop", "Firefox")],
            &[("/home/u/doc.md", false), ("/home/u/proj", true)],
        );
        let results = te.engine.search("f");
        let mut prev = i64::MAX;
        for r in &results {
            assert!(r.score <= prev, "results not sorted desc: {results:?}");
            prev = r.score;
        }
    }
}
