//! Application shell: tabs, welcome page, clone/init, the settings window.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{self, Align, Align2, Color32, Context, CornerRadius, CursorIcon, Key, Layout, Painter, Rect, ScrollArea, Sense, Stroke, StrokeKind, TextureHandle, Ui, ViewportBuilder, ViewportCommand, ViewportId, pos2, vec2};

use crate::activity::{self, Activity, Event, Others};
use crate::git::{self, OpResult};
use crate::icon;
use crate::open_in;
use crate::prefs::{Prefs, Tools};
use crate::repo::RepoView;
use crate::theme::{self, Colors, Mode, PaletteStyle, SEEDS, ThemePrefs, shape};
use crate::widgets::{self as w, Kind, ic};

struct CloneForm {
    url: String,
    parent: String,
    name: String,
}

impl CloneForm {
    /// Folder git will create: the explicit name, or the last URL segment.
    fn target(&self) -> PathBuf {
        let from_url = self.url.trim().trim_end_matches('/').rsplit(['/', ':', '\\']).next().unwrap_or("").trim_end_matches(".git");
        let name = if self.name.trim().is_empty() { from_url } else { self.name.trim() };
        PathBuf::from(self.parent.trim()).join(name)
    }
}

pub struct App {
    prefs: Prefs,
    colors: Colors,
    system_dark: bool,
    repos: Vec<RepoView>,
    active: Option<usize>,
    logo: Option<(Color32, TextureHandle)>,
    settings: bool,
    /// Colors for the settings window, kept while the theme they were built from stands:
    /// one set per palette style, then light and dark.
    previews: Option<(ThemePrefs, bool, Vec<Colors>, [Colors; 2])>,
    clone_form: Option<CloneForm>,
    cloning: bool,
    clone_tx: Sender<(PathBuf, OpResult)>,
    clone_rx: Receiver<(PathBuf, OpResult)>,
    notice: Option<(String, bool)>,
    focused: bool,
    /// Preferences changed in memory and are not on disk yet.
    dirty: bool,
    /// The page the settings window shows.
    section: Section,
    auto: AutoFetch,
}

/// Keeps the more active repositories fetched: see `activity` for which and how often.
struct AutoFetch {
    stats: Activity,
    /// The stats changed and are not on disk yet; when they were last written.
    unsaved: bool,
    saved: i64,
    tx: Sender<Looked>,
    rx: Receiver<Looked>,
    /// Repositories being fetched in the background now, and those waiting their turn.
    running: BTreeSet<PathBuf>,
    queue: VecDeque<PathBuf>,
    /// When a background fetch of each was last started: one that fails waits its
    /// pause like any other, and is not tried again at once.
    tried: BTreeMap<PathBuf, i64>,
    /// Those whose last background fetch did not work: offline, or no way to sign in unasked.
    failed: BTreeSet<PathBuf>,
    /// The tab the last visit was counted for.
    visited: Option<PathBuf>,
    /// When it was last decided what to fetch.
    planned: i64,
}

/// What a background look at a repository found.
struct Looked {
    repo: PathBuf,
    /// A fetch was part of the look; and it worked.
    tried: bool,
    fetched: bool,
    /// The fetch brought something.
    changed: bool,
    others: Others,
}

/// Looks at `repo` away from the UI: fetches it when `fetch` says so, then counts
/// what other people did there. The answer comes back through `tx`.
fn look_at(tx: &Sender<Looked>, ctx: &Context, repo: PathBuf, fetch: bool) {
    let (tx, ctx) = (tx.clone(), ctx.clone());
    std::thread::spawn(move || {
        let (fetched, changed) = if fetch { git::fetch_in_background(&repo) } else { (false, false) };
        let (log, me) = git::others_log(&repo);
        let _ = tx.send(Looked { others: Others::from_log(&log, &me), repo, tried: fetch, fetched, changed }); // receiver gone = app closed
        ctx.request_repaint();
    });
}

/// The pages of the settings window, in the order of its list.
#[derive(Clone, Copy, PartialEq)]
enum Section {
    Appearance,
    Tools,
    Fetch,
}

impl Section {
    const ALL: [(Section, &str, &str); 3] = [(Section::Appearance, ic::PALETTE, "Appearance"), (Section::Tools, ic::TOOLS, "External tools"), (Section::Fetch, ic::FETCH, "Auto fetch")];
}

fn home_dir() -> String {
    std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default()
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, open: Option<PathBuf>) -> Self {
        let ctx = &cc.egui_ctx;
        theme::install_fonts(ctx);
        let prefs = Prefs::load();
        let system_dark = ctx.system_theme() != Some(egui::Theme::Light);
        let colors = Colors::build(&prefs.theme, system_dark);
        theme::apply(ctx, &colors);
        ctx.set_zoom_factor(prefs.zoom.clamp(0.6, 2.0));
        // Finding installed editors takes a moment; have it done before the menu is opened.
        std::thread::spawn(|| {
            crate::open_in::targets();
        });
        let (clone_tx, clone_rx) = channel();
        let (tx, rx) = channel();
        let auto = AutoFetch { stats: Activity::load(), unsaved: false, saved: activity::now(), tx, rx, running: BTreeSet::new(), queue: VecDeque::new(), tried: BTreeMap::new(), failed: BTreeSet::new(), visited: None, planned: 0 };
        let mut app = Self {
            prefs,
            colors,
            system_dark,
            repos: Vec::new(),
            active: None,
            logo: None,
            settings: false,
            previews: None,
            clone_form: None,
            cloning: false,
            clone_tx,
            clone_rx,
            notice: None,
            focused: true,
            dirty: false,
            section: Section::Appearance,
            auto,
        };
        for path in app.prefs.open.clone().into_iter().chain(open) {
            app.open_repo(ctx, &path);
        }
        app
    }

    // ------------------------------------------------------------ state

    fn save_prefs(&mut self) {
        self.prefs.open = self.repos.iter().map(|r| r.path.clone()).collect();
        self.dirty = false;
        if let Err(reason) = self.prefs.save() {
            self.notice = Some((reason, true));
        }
    }

    fn retheme(&mut self, ctx: &Context) {
        self.colors = Colors::build(&self.prefs.theme, self.system_dark);
        theme::apply(ctx, &self.colors);
    }

    fn open_repo(&mut self, ctx: &Context, path: &Path) {
        let Some(root) = git::root(path) else {
            self.notice = Some((format!("{} is not a git repository", path.display()), true));
            return;
        };
        self.active = Some(match self.repos.iter().position(|r| r.path == root) {
            Some(index) => index,
            None => {
                let folders = self.prefs.open_folders.get(&root.display().to_string()).cloned().unwrap_or_default();
                let mut repo = RepoView::new(root.clone(), self.prefs.history_limit, folders, ctx);
                repo.folder_colors.clone_from(self.prefs.colors_of(&root));
                self.repos.push(repo);
                look_at(&self.auto.tx, ctx, root.clone(), false);
                self.repos.len() - 1
            }
        });
        self.prefs.remember(&root);
        self.save_prefs();
    }

    fn close_repo(&mut self, index: usize) {
        self.repos.remove(index);
        self.active = match self.active {
            Some(active) if active > index => Some(active - 1),
            Some(active) if active == index => index.checked_sub(1).or((!self.repos.is_empty()).then_some(0)),
            other => other,
        };
        self.save_prefs();
    }

    // ponytail: native dialogs block the UI thread while open; move to rfd::AsyncFileDialog if that bites.
    fn browse_and_open(&mut self, ctx: &Context) {
        if let Some(folder) = rfd::FileDialog::new().set_title("Open repository").pick_folder() {
            self.open_repo(ctx, &folder);
        }
    }

    fn init_repo(&mut self, ctx: &Context) {
        let Some(folder) = rfd::FileDialog::new().set_title("Create repository in folder").pick_folder() else { return };
        if git::root(&folder).is_none() {
            let result = git::init(&folder);
            if !result.ok {
                self.notice = Some((format!("Init failed: {}", result.error), true));
                return;
            }
        }
        self.open_repo(ctx, &folder);
    }

    fn start_clone(&mut self, ctx: &Context, form: &CloneForm) {
        let (tx, ctx, target) = (self.clone_tx.clone(), ctx.clone(), form.target());
        let (url, parent, name) = (form.url.trim().to_string(), PathBuf::from(form.parent.trim()), form.name.trim().to_string());
        self.cloning = true;
        std::thread::spawn(move || {
            let _ = tx.send((target, git::clone(&url, &parent, &name)));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self, ctx: &Context) {
        let system_dark = ctx.system_theme().map_or(self.system_dark, |t| t == egui::Theme::Dark);
        if system_dark != self.system_dark {
            self.system_dark = system_dark;
            self.retheme(ctx);
        }
        while let Ok((target, result)) = self.clone_rx.try_recv() {
            self.cloning = false;
            if result.ok {
                self.open_repo(ctx, &target);
            } else {
                self.notice = Some((format!("Clone failed: {}", result.error.trim()), true));
            }
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        for path in dropped {
            self.open_repo(ctx, &path);
        }
        let mut requests = Vec::new();
        for repo in &mut self.repos {
            repo.poll(ctx);
            requests.extend(repo.open_request.take());
        }
        for path in requests {
            self.open_repo(ctx, &path);
        }
        // Remember the zoom (Ctrl with plus or minus) and which branch folders are open.
        let mut changed = ctx.zoom_factor() != self.prefs.zoom;
        self.prefs.zoom = ctx.zoom_factor();
        for repo in &self.repos {
            let stored = self.prefs.open_folders.entry(repo.path.display().to_string()).or_default();
            if *stored != repo.opened {
                stored.clone_from(&repo.opened);
                changed = true;
            }
        }
        // Folder colors: at most one tab changed its own in this frame. Those are stored
        // first; then every tab shows what is stored, which is one set when colors are shared.
        if let Some(repo) = self.repos.iter().find(|repo| self.prefs.colors_of(&repo.path) != &repo.folder_colors) {
            changed |= self.prefs.set_colors(&repo.path, &repo.folder_colors);
        }
        self.show_stored_colors();
        // Written once the mouse is up, so dragging a splitter is one write, not hundreds.
        self.dirty |= changed;
        if self.dirty && !ctx.input(|i| i.pointer.any_down()) {
            self.save_prefs();
        }
        // Files may have changed while another window had focus.
        let focused = ctx.input(|i| i.focused);
        let refocus = focused && !self.focused;
        if refocus && let Some(repo) = self.active.and_then(|i| self.repos.get_mut(i)).filter(|r| !r.is_busy()) {
            repo.reload(ctx);
        }
        self.focused = focused;
        self.keep_fetched(ctx, refocus);
    }

    /// Counts what the user does in each repository, and fetches the more active half
    /// of them in the background: each when its pause is over, and all that are over a
    /// minute old when the window comes back (`refocus`).
    fn keep_fetched(&mut self, ctx: &Context, refocus: bool) {
        let now = activity::now();
        let Self { auto, repos, prefs, active, notice, .. } = self;
        let front = active.and_then(|index| repos.get(index)).map(|repo| repo.path.clone());
        let mut seen: Vec<(PathBuf, Event)> = Vec::new();
        if front != auto.visited {
            seen.extend(front.clone().map(|repo| (repo, Event::Visit)));
            auto.visited = front;
        } else if refocus {
            seen.extend(front.map(|repo| (repo, Event::Focus)));
        }
        for repo in repos.iter_mut() {
            seen.extend(repo.events.drain(..).map(|event| (repo.path.clone(), event)));
        }
        for (repo, event) in seen {
            let stats = auto.stats.of_mut(&repo);
            stats.record(event, now);
            // The user's own fetch counts as one, and may have brought other people's work.
            if matches!(event, Event::Fetch | Event::Pull) {
                stats.fetched = now;
                look_at(&auto.tx, ctx, repo, false);
            }
            auto.unsaved = true;
        }
        while let Ok(looked) = auto.rx.try_recv() {
            auto.running.remove(&looked.repo);
            let stats = auto.stats.of_mut(&looked.repo);
            stats.others = looked.others;
            if looked.fetched {
                stats.fetched = now;
                auto.failed.remove(&looked.repo);
            } else if looked.tried {
                auto.failed.insert(looked.repo.clone());
            }
            auto.unsaved = true;
            if looked.changed && let Some(tab) = repos.iter_mut().find(|tab| tab.path == looked.repo) {
                tab.refresh_refs(ctx);
            }
        }
        if !prefs.auto_fetch {
            auto.queue.clear();
        } else if refocus || now - auto.planned >= 5 {
            auto.planned = now;
            for (repo, score) in auto.stats.kept(&prefs.repos, now) {
                let last = auto.stats.of(&repo).map_or(0, |stats| stats.fetched).max(auto.tried.get(&repo).copied().unwrap_or(0));
                if activity::due(score, last, now, refocus) && !auto.running.contains(&repo) && !auto.queue.contains(&repo) {
                    auto.queue.push_back(repo);
                }
            }
        }
        // Two at a time. One whose tab is in the middle of something waits for the next plan.
        while auto.running.len() < 2
            && let Some(repo) = auto.queue.pop_front()
        {
            if repos.iter().any(|tab| tab.path == repo && tab.is_busy()) || !repo.join(".git").exists() {
                continue;
            }
            auto.tried.insert(repo.clone(), now);
            auto.running.insert(repo.clone());
            look_at(&auto.tx, ctx, repo, true);
        }
        if auto.unsaved && now - auto.saved >= 30 {
            (auto.unsaved, auto.saved) = (false, now);
            if let Err(reason) = auto.stats.save() {
                *notice = Some((reason, true));
            }
        }
        // Wake up for the next plan even when nothing else happens.
        if prefs.auto_fetch {
            ctx.request_repaint_after(std::time::Duration::from_secs(5));
        }
    }

    fn logo(&mut self, ctx: &Context) -> TextureHandle {
        let key = self.colors.primary;
        if let Some((cached, texture)) = &self.logo
            && *cached == key
        {
            return texture.clone();
        }
        // Themed like an Android adaptive icon: the mark takes the primary color.
        let rgb = |c: Color32| [c.r(), c.g(), c.b()];
        let size = 192;
        let pixels = icon::render(size, rgb(self.colors.primary), rgb(self.colors.on_primary));
        let image = egui::ColorImage::from_rgba_unmultiplied([size, size], &pixels);
        let texture = ctx.load_texture("spoon-logo", image, egui::TextureOptions::LINEAR);
        self.logo = Some((key, texture.clone()));
        texture
    }

    fn paint_logo(&mut self, ui: &Ui, rect: Rect) {
        let texture = self.logo(ui.ctx());
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        ui.painter().image(texture.id(), rect, uv, Color32::WHITE);
    }

    // ------------------------------------------------------------ top bar

    fn top_bar(&mut self, ui: &mut Ui, rect: Rect) {
        let c = self.colors;
        let ctx = ui.ctx().clone();
        self.paint_logo(ui, Rect::from_center_size(pos2(rect.left() + 40.0, rect.center().y), vec2(34.0, 34.0)));

        let tabs = Rect::from_min_max(pos2(rect.left() + 80.0, rect.top()), pos2(rect.right() - 64.0, rect.bottom()));
        let mut close = None;
        w::hchild(ui, "tabs", tabs, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ScrollArea::horizontal().id_salt("tabs-scroll").show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    if tab(ui, &c, ic::HOME, "Home", self.active.is_none(), false).0 {
                        self.active = None;
                    }
                    for (i, repo) in self.repos.iter().enumerate() {
                        let (clicked, closed) = tab(ui, &c, ic::FOLDER, &repo.name, self.active == Some(i), true);
                        if closed {
                            close = Some(i);
                        } else if clicked {
                            self.active = Some(i);
                        }
                    }
                    if w::icon_btn(ic::ADD, "Open repository").size(36.0).show(ui).clicked() {
                        self.browse_and_open(&ctx);
                    }
                    if self.cloning {
                        let (spot, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                        w::loading_indicator(ui, spot.center(), 11.0);
                        ui.label(egui::RichText::new("Cloning\u{2026}").font(theme::emph(13.0)).color(c.on_surface_variant));
                    }
                });
            });
        });
        if let Some(index) = close {
            self.close_repo(index);
        }

        let actions = Rect::from_min_max(pos2(rect.right() - 60.0, rect.top()), pos2(rect.right() - 12.0, rect.bottom()));
        w::hchild(ui, "bar-actions", actions, |ui| {
            if w::icon_btn(ic::SETTINGS, "Settings").selected(self.settings).show(ui).clicked() {
                // Already open: bring the window forward instead of a second one.
                if std::mem::replace(&mut self.settings, true) {
                    ctx.send_viewport_cmd_to(settings_window_id(), ViewportCommand::Focus);
                }
            }
        });
    }

    // ------------------------------------------------------------ welcome

    fn welcome(&mut self, ui: &mut Ui, rect: Rect) {
        let c = self.colors;
        let ctx = ui.ctx().clone();
        let width = (rect.width() - 48.0).min(760.0);
        let column = Rect::from_min_size(pos2(rect.center().x - width / 2.0, rect.top() + 12.0), vec2(width, rect.height() - 24.0));

        let hero = Rect::from_min_size(column.min, vec2(width, 208.0));
        w::card(ui, hero, c.surface, shape::EXTRA_LARGE);
        self.paint_logo(ui, Rect::from_center_size(pos2(hero.left() + 96.0, hero.center().y), vec2(128.0, 128.0)));
        let text_x = hero.left() + 190.0;
        let p = ui.painter();
        p.text(pos2(text_x, hero.top() + 62.0), Align2::LEFT_CENTER, "Spoon", theme::emph(44.0), c.on_surface);
        p.text(pos2(text_x + 2.0, hero.top() + 104.0), Align2::LEFT_CENTER, "A Git client with a commit graph, written in Rust.", theme::body(15.0), c.on_surface_variant);
        let buttons = Rect::from_min_size(pos2(text_x, hero.top() + 132.0), vec2(hero.right() - text_x - 16.0, 48.0));
        w::hchild(ui, "hero-actions", buttons, |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if w::btn("Open").icon(ic::FOLDER_OPEN).height(48.0).show(ui).clicked() {
                self.browse_and_open(&ctx);
            }
            if w::btn("Clone").icon(ic::CLOUD).kind(Kind::Tonal).height(48.0).enabled(!self.cloning).show(ui).clicked() {
                self.clone_form = Some(CloneForm { url: String::new(), parent: home_dir(), name: String::new() });
            }
            if w::btn("New").icon(ic::NEW_FOLDER).kind(Kind::Tonal).height(48.0).show(ui).clicked() {
                self.init_repo(&ctx);
            }
        });

        let title = pos2(column.left() + 12.0, hero.bottom() + 30.0);
        ui.painter().text(title, Align2::LEFT_CENTER, "Repositories", theme::emph(16.0), c.on_surface);
        let list = Rect::from_min_max(pos2(column.left(), hero.bottom() + 52.0), column.max);
        w::card(ui, list, c.surface, shape::EXTRA_LARGE);
        if self.prefs.repos.is_empty() {
            w::empty_state(ui, list, ic::FOLDER_OPEN, "No repositories yet", "Open one, or drop a folder onto this window");
            return;
        }
        let repos = self.prefs.repos.clone();
        let (mut open, mut forget) = (None, None);
        w::rows(ui, "known-repos", list.shrink(10.0), 56.0, repos.len(), None, |ui, range| {
            for i in range {
                let path = &repos[i];
                let (row, resp) = w::row(ui, 56.0);
                w::row_bg(ui, row, &resp, false);
                let p = ui.painter();
                let spot = pos2(row.left() + 30.0, row.center().y);
                p.circle_filled(spot, 18.0, c.secondary_container);
                w::icon_at(p, spot, ic::FOLDER, 18.0, c.on_secondary_container);
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let line = Rect::from_min_max(pos2(row.left() + 60.0, row.top() + 8.0), pos2(row.right() - 48.0, row.top() + 28.0));
                w::label_in(p, line, &name, theme::emph(14.5), c.on_surface);
                w::label_in(p, line.translate(vec2(0.0, 20.0)), &path.display().to_string(), theme::body(12.0), c.on_surface_variant);
                if ui.rect_contains_pointer(row) {
                    let button = Rect::from_center_size(pos2(row.right() - 26.0, row.center().y), vec2(30.0, 30.0));
                    if w::icon_btn(ic::CLOSE, "Remove from list").size(30.0).show_at(ui, resp.id.with("forget"), button).clicked() {
                        forget = Some(i);
                    }
                }
                if resp.clicked() {
                    open = Some(path.clone());
                }
            }
        });
        if let Some(index) = forget {
            self.prefs.repos.remove(index);
            self.save_prefs();
        } else if let Some(path) = open {
            self.open_repo(&ctx, &path);
        }
    }

    // ------------------------------------------------------------ dialogs

    fn clone_dialog(&mut self, ctx: &Context) {
        let Some(form) = &mut self.clone_form else { return };
        let (action, dismissed) = w::dialog(ctx, "clone-dialog", ic::CLOUD, "Clone repository", 500.0, |ui| {
            w::field_label(ui, "URL");
            let width = ui.available_width();
            w::text_field(ui, &mut form.url, "https://example.com/team/repo.git", Some(ic::LINK), width);
            w::field_label(ui, "Parent folder");
            ui.horizontal(|ui| {
                w::text_field(ui, &mut form.parent, "Where to put the clone", Some(ic::FOLDER), width - 104.0);
                if w::btn("Browse").kind(Kind::Tonal).show(ui).clicked()
                    && let Some(folder) = rfd::FileDialog::new().pick_folder()
                {
                    form.parent = folder.display().to_string();
                }
            });
            w::field_label(ui, "Folder name");
            w::text_field(ui, &mut form.name, "Optional: defaults to the repository name", None, width);
            let valid = !form.url.trim().is_empty() && Path::new(form.parent.trim()).is_dir();
            w::dialog_actions(ui, "Clone", Kind::Filled, valid)
        });
        match action {
            Some(true) => {
                let form = self.clone_form.take();
                if let Some(form) = form {
                    self.start_clone(ctx, &form);
                }
            }
            Some(false) => self.clone_form = None,
            None if dismissed => self.clone_form = None,
            None => {}
        }
    }

    /// The diff program picked in Settings: its name and the command git runs. `None`
    /// when none is picked, or the one picked is no longer on this machine.
    fn diff_tool(&self) -> Option<(String, String)> {
        let tools = &self.prefs.tools;
        match tools.diff_tool.as_str() {
            "" => None,
            Tools::CUSTOM => Some(("The diff tool".to_string(), tools.diff_command.trim().to_string())).filter(|(_, command)| !command.is_empty()),
            name => open_in::diff_tools().iter().find(|tool| tool.name == name).map(|tool| (tool.name.clone(), tool.command())),
        }
    }

    /// The settings window: its sections listed down the left, the chosen one beside them.
    fn settings_window(&mut self, ctx: &Context) {
        if !self.settings {
            return;
        }
        let builder = ViewportBuilder::default()
            .with_title("Settings - Spoon")
            .with_inner_size([1300.0, 790.0])
            .with_min_inner_size([1260.0, 640.0])
            .with_icon(crate::window_icon());
        let close = ctx.show_viewport_immediate(settings_window_id(), builder, |ui, _| {
            let c = self.colors;
            let rect = ui.max_rect();
            ui.painter().rect_filled(rect, 0.0, c.surface_container);
            let area = rect.shrink(24.0);
            let list = Rect::from_min_size(area.min, vec2(196.0, area.height()));
            ui.painter().text(pos2(list.left() + 16.0, list.top() + 32.0), Align2::LEFT_CENTER, "Settings", theme::emph(22.0), c.on_surface);
            w::child(ui, "settings-sections", list.with_min_y(list.top() + 80.0), |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for (section, icon, label) in Section::ALL {
                    if section_item(ui, &c, icon, label, self.section == section) {
                        self.section = section;
                    }
                }
            });
            let page = Rect::from_min_max(pos2(list.right() + 24.0, area.top()), area.max);
            match self.section {
                Section::Appearance => self.appearance_page(ui, page),
                Section::Tools => self.tools_page(ui, page),
                Section::Fetch => self.fetch_page(ui, page),
            }
            ui.input(|i| i.viewport().close_requested() || i.key_pressed(Key::Escape))
        });
        if close {
            self.settings = false;
        }
    }

    /// The programs Spoon hands work to. For now: the one that shows a diff.
    fn fetch_page(&mut self, ui: &mut Ui, area: Rect) {
        let c = self.colors;
        page_head(ui, &c, area, ic::FETCH, "Auto fetch", "The repositories you use most are fetched on their own, so they are up to date when you look.");
        let column = Rect::from_min_max(pos2(area.left(), area.top() + 80.0), pos2(area.left() + 720.0f32.min(area.width()), area.bottom()));
        let now = activity::now();
        let mut on = self.prefs.auto_fetch;
        let ranked = self.auto.stats.ranked(&self.prefs.repos, now);
        let kept = if on { self.auto.stats.kept(&self.prefs.repos, now).len() } else { 0 };
        w::child(ui, "fetch-page", column, |ui| {
            ScrollArea::vertical().id_salt("fetch-page").auto_shrink(false).show(ui, |ui| {
                let note = |ui: &mut Ui, text: &str| {
                    ui.label(egui::RichText::new(text).font(theme::body(12.5)).color(c.on_surface_variant));
                };
                let card = egui::Frame::new().fill(c.surface).corner_radius(w::radius(28.0)).inner_margin(egui::Margin::symmetric(22, 14));
                card.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    w::switch(ui, &mut on, "Keep active repositories fetched");
                    ui.add_space(8.0);
                    note(ui, "The more active half of your repositories is fetched in the background: every two minutes while one is in heavy use, down to every half hour. Coming back to Spoon fetches them as well, unless the last fetch is under a minute old.");
                });
                ui.add_space(12.0);
                card.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    w::field_label(ui, "Repositories");
                    note(ui, "Most active first. Activity is three parts what you do (visits, commits, pulls, pushes; it fades over days) and one part what others do (their commits and pull requests of the last two weeks).");
                    ui.add_space(6.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (place, (repo, score)) in ranked.iter().enumerate() {
                        let stats = self.auto.stats.of(repo).cloned().unwrap_or_default();
                        let state = match (self.auto.running.contains(repo), place < kept && *score > 0.0) {
                            (true, _) => "Fetching now".to_string(),
                            (_, true) if self.auto.failed.contains(repo) => "Last fetch failed".to_string(),
                            (_, true) => format!("Every {} min", (activity::pause(*score) as f32 / 60.0).round()),
                            (_, false) => "Not kept fetched".to_string(),
                        };
                        let fetched = match crate::repo::ago(stats.fetched, now, "long").as_str() {
                            _ if stats.fetched == 0 => "Not fetched yet".to_string(),
                            "now" => "Fetched just now".to_string(),
                            ago => format!("Fetched {ago} ago"),
                        };
                        activity_row(ui, &c, repo, stats.mine(now), stats.others.score(), &state, &fetched, place < kept && *score > 0.0);
                    }
                });
            });
        });
        if on != self.prefs.auto_fetch {
            self.prefs.auto_fetch = on;
            self.save_prefs();
        }
    }

    fn tools_page(&mut self, ui: &mut Ui, area: Rect) {
        let c = self.colors;
        let mut tools = self.prefs.tools.clone();
        page_head(ui, &c, area, ic::TOOLS, "External tools", "Programs Spoon hands a job to. They are found on this computer when Spoon starts.");

        // The card is as tall as what it holds: one setting should not look like an empty form.
        let column = Rect::from_min_max(pos2(area.left(), area.top() + 80.0), pos2(area.left() + 720.0f32.min(area.width()), area.bottom()));
        w::child(ui, "tools-diff", column, |ui| {
            egui::Frame::new().fill(c.surface).corner_radius(w::radius(28.0)).inner_margin(egui::Margin::symmetric(22, 12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let note = |ui: &mut Ui, text: &str| {
                    ui.label(egui::RichText::new(text).font(theme::body(12.5)).color(c.on_surface_variant));
                };
                w::field_label(ui, "Diff tool");
                note(ui, "Shows a file's changes in another program. Spoon's own diff stays where it is.");
                ui.add_space(10.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                if choice_row(ui, &c, "None", "Only Spoon's own diff", tools.diff_tool.is_empty()) {
                    tools.diff_tool.clear();
                }
                for tool in open_in::diff_tools() {
                    if choice_row(ui, &c, &tool.name, &tool.location(), tools.diff_tool == tool.name) {
                        tools.diff_tool.clone_from(&tool.name);
                    }
                }
                if choice_row(ui, &c, "Another program", "A command line of your own", tools.diff_tool == Tools::CUSTOM) {
                    tools.diff_tool = Tools::CUSTOM.to_string();
                }
                if tools.diff_tool == Tools::CUSTOM {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.add_space(44.0);
                        let width = ui.available_width();
                        w::text_field(ui, &mut tools.diff_command, "For example: meld", Some(ic::TERMINAL), width);
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.add_space(44.0);
                        note(ui, "Spoon adds the old file and the new file at the end of this line.");
                    });
                }
                ui.add_space(16.0);
                note(ui, "To use it, right-click a file in a commit or in Changes, or press the compare button above a diff.");
                ui.add_space(10.0);
            });
        });

        if tools != self.prefs.tools {
            self.prefs.tools = tools;
            self.dirty = true;
        }
    }

    /// Theme, source color, palette style and contrast on the left; on the right the
    /// same choice shown on a small piece of Spoon, by day and by night. Changes apply
    /// at once, so there is nothing to confirm.
    /// Gives every tab the folder colors that are stored for it.
    fn show_stored_colors(&mut self) {
        for repo in &mut self.repos {
            let stored = self.prefs.colors_of(&repo.path);
            if &repo.folder_colors != stored {
                repo.folder_colors.clone_from(stored);
            }
        }
    }

    fn appearance_page(&mut self, ui: &mut Ui, area: Rect) {
        let c = self.colors;
        let ctx = ui.ctx().clone();
        let key = (self.prefs.theme, self.system_dark);
        if self.previews.as_ref().is_none_or(|(prefs, dark, ..)| (*prefs, *dark) != key) {
            let styles = PaletteStyle::ALL.map(|style| Colors::build(&ThemePrefs { style, ..key.0 }, key.1)).to_vec();
            let modes = [Mode::Light, Mode::Dark].map(|mode| Colors::build(&ThemePrefs { mode, ..key.0 }, key.1));
            self.previews = Some((key.0, key.1, styles, modes));
        }
        let Some((styles, modes)) = self.previews.as_ref().map(|(.., styles, modes)| (styles.clone(), *modes)) else { return };
        let mut prefs = self.prefs.theme;
        let mut share = self.prefs.share_folder_colors;

        let p = ui.painter().clone();
        let head = page_head(ui, &c, area, ic::PALETTE, "Appearance", "Every color in Spoon is derived from one source color.");
        let reset = Rect::from_min_max(pos2(head.right() - 180.0, head.top()), head.max);
        w::hchild(ui, "appearance-reset", reset, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if w::btn("Reset appearance").kind(Kind::Text).enabled(prefs != ThemePrefs::default()).show(ui).clicked() {
                    prefs = ThemePrefs::default();
                }
            });
        });

        let body = Rect::from_min_max(pos2(area.left(), head.bottom() + 16.0), area.max);
        let controls = Rect::from_min_size(body.min, vec2(600.0, body.height()));
        w::card(ui, controls, c.surface, 28.0);
        // Scrolls when the window is lower than the controls are tall.
        let scrolled = |ui: &mut Ui, add: &mut dyn FnMut(&mut Ui)| drop(ScrollArea::vertical().id_salt("appearance-controls").auto_shrink(false).show(ui, |ui| add(ui)));
        w::child(ui, "appearance-controls", controls.shrink2(vec2(22.0, 8.0)), |ui| scrolled(ui, &mut |ui| {
            let hint = |ui: &mut Ui, text: &str| {
                ui.add_space(8.0);
                ui.label(egui::RichText::new(text).font(theme::body(12.5)).color(c.on_surface_variant));
            };
            w::field_label(ui, "Theme");
            let modes = [(Mode::System, Some(ic::AUTO), "System"), (Mode::Light, Some(ic::LIGHT), "Light"), (Mode::Dark, Some(ic::DARK), "Dark")];
            w::segmented(ui, "mode", &mut prefs.mode, &modes, 40.0);
            hint(ui, "System follows the light or dark setting of your computer.");

            w::field_label(ui, "Source color");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                for seed in SEEDS {
                    if swatch(ui, &c, seed, prefs.seed == seed) {
                        prefs.seed = seed;
                    }
                }
                // Any other color: the same size and roundness as the presets.
                ui.spacing_mut().interact_size = vec2(44.0, 44.0);
                let widgets = &mut ui.visuals_mut().widgets;
                for state in [&mut widgets.inactive, &mut widgets.hovered, &mut widgets.active, &mut widgets.open] {
                    state.corner_radius = CornerRadius::same(22);
                }
                ui.color_edit_button_srgb(&mut prefs.seed).on_hover_text("Any other color");
            });
            hint(ui, "Pick one of these, or any other color with the last swatch.");

            w::field_label(ui, "Palette style");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (style, colors) in PaletteStyle::ALL.into_iter().zip(&styles) {
                    if style_preview(ui, &c, colors, style.label(), prefs.style == style) {
                        prefs.style = style;
                    }
                }
            });
            hint(ui, "How far the other colors move away from the source color.");

            w::field_label(ui, "Contrast");
            let mut level = (prefs.contrast * 2.0).round() as i32;
            let levels = [(0, Some(ic::CONTRAST), "Standard"), (1, None, "Medium"), (2, None, "High")];
            if w::segmented(ui, "contrast", &mut level, &levels, 40.0) {
                prefs.contrast = level as f32 / 2.0;
            }
            hint(ui, "Higher contrast makes text and outlines stand out more.");

            w::field_label(ui, "Folder colors");
            w::switch(ui, &mut share, "Same in every repository");
            hint(ui, "A branch folder such as feat then has one color in all of them. Turned off, each repository has its own colors again.");
            ui.add_space(12.0);
        }));

        // One card, day above night, so a color is judged in both before it is kept.
        let preview = Rect::from_min_max(pos2(controls.right() + 16.0, body.top()), body.max);
        let in_dark = match prefs.mode {
            Mode::System => self.system_dark,
            mode => mode == Mode::Dark,
        };
        let (day, night) = preview.split_top_bottom_at_fraction(0.5);
        paint_preview(&p, day, &modes[0], "Light", !in_dark, CornerRadius { nw: 28, ne: 28, sw: 0, se: 0 });
        paint_preview(&p, night, &modes[1], "Dark", in_dark, CornerRadius { nw: 0, ne: 0, sw: 28, se: 28 });
        // The half in use has the window's own background: the outline keeps the card whole.
        p.rect_stroke(preview, w::radius(28.0), Stroke::new(1.0, c.outline_variant), StrokeKind::Inside);

        if prefs != self.prefs.theme {
            self.prefs.theme = prefs;
            self.retheme(&ctx);
            self.save_prefs();
        }
        if share != self.prefs.share_folder_colors {
            let lead = self.active.and_then(|index| self.repos.get(index)).map(|repo| repo.path.clone());
            self.prefs.share_colors(share, lead.as_deref());
            // At once, before a tab's old colors are taken for a change made in it.
            self.show_stored_colors();
            self.save_prefs();
        }
    }
}

/// The top of a settings page: what the page is, and the one sentence that explains
/// everything on it. Returns the rectangle it takes.
fn page_head(ui: &Ui, c: &Colors, area: Rect, icon: &str, title: &str, about: &str) -> Rect {
    let p = ui.painter();
    let head = Rect::from_min_size(area.min, vec2(area.width(), 64.0));
    let mark = pos2(head.left() + 28.0, head.center().y);
    w::cookie(p, mark, 27.0, 8.0, 0.08, 0.0, c.primary_container);
    w::icon_at(p, mark, icon, 24.0, c.on_primary_container);
    p.text(pos2(head.left() + 70.0, head.top() + 20.0), Align2::LEFT_CENTER, title, theme::emph(24.0), c.on_surface);
    p.text(pos2(head.left() + 70.0, head.top() + 46.0), Align2::LEFT_CENTER, about, theme::body(13.5), c.on_surface_variant);
    head
}

/// A repository in the auto fetch page: its name, how active the user and other people
/// are in it (0 to 1 each), how often it is fetched, and when it last was.
#[allow(clippy::too_many_arguments)]
fn activity_row(ui: &mut Ui, c: &Colors, repo: &Path, mine: f32, others: f32, state: &str, fetched: &str, kept: bool) {
    let (row, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::hover());
    let p = ui.painter();
    let name = repo.file_name().map_or_else(|| repo.display().to_string(), |name| name.to_string_lossy().into_owned());
    let texts = row.right() - 150.0;
    let meters = texts - 250.0;
    w::label_in(p, Rect::from_min_max(row.min, pos2(meters - 12.0, row.bottom())), &name, theme::emph(13.5), if kept { c.on_surface } else { c.on_surface_variant });
    for (n, (label, value, fill)) in [("You", mine, c.primary), ("Others", others, c.tertiary)].into_iter().enumerate() {
        let left = meters + n as f32 * 122.0;
        p.text(pos2(left, row.center().y - 9.0), Align2::LEFT_CENTER, label, theme::body(11.5), c.on_surface_variant);
        let track = Rect::from_min_size(pos2(left, row.center().y + 3.0), vec2(104.0, 6.0));
        p.rect_filled(track, w::radius(3.0), c.surface_highest);
        if value > 0.0 {
            p.rect_filled(track.with_max_x(track.left() + (track.width() * value).max(6.0)), w::radius(3.0), fill);
        }
    }
    p.text(pos2(texts, row.center().y - 9.0), Align2::LEFT_CENTER, state, theme::emph(12.5), if kept { c.on_surface } else { c.outline });
    p.text(pos2(texts, row.center().y + 8.0), Align2::LEFT_CENTER, fetched, theme::body(12.0), c.on_surface_variant);
    resp.on_hover_text(repo.display().to_string());
}

/// One section in the settings window's list.
fn section_item(ui: &mut Ui, c: &Colors, icon: &str, label: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id.with("selected"), selected, 0.2);
    let p = ui.painter();
    let hover = Colors::state(c.surface_container, c.on_surface, if resp.hovered() { 0.08 } else { 0.0 });
    p.rect_filled(rect, w::radius(24.0), hover.lerp_to_gamma(c.secondary_container, t));
    let fg = c.on_surface_variant.lerp_to_gamma(c.on_secondary_container, t);
    w::icon_at(p, pos2(rect.left() + 26.0, rect.center().y), icon, 20.0, fg);
    let font = if selected { theme::emph(14.0) } else { theme::body(14.0) };
    p.text(pos2(rect.left() + 50.0, rect.center().y), Align2::LEFT_CENTER, label, font, fg);
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// One of several exclusive choices: a radio mark, its name, and a quieter detail.
fn choice_row(ui: &mut Ui, c: &Colors, label: &str, detail: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::click());
    let p = ui.painter();
    let fill = Colors::state(c.surface, c.on_surface, if resp.hovered() { 0.08 } else { 0.0 });
    p.rect_filled(rect, w::radius(22.0), if selected { c.surface_high } else { fill });
    let (mark, tint) = if selected { (ic::RADIO_ON, c.primary) } else { (ic::RADIO_OFF, c.on_surface_variant) };
    w::icon_at(p, pos2(rect.left() + 22.0, rect.center().y), mark, 20.0, tint);
    let font = if selected { theme::emph(14.0) } else { theme::body(14.0) };
    let end = rect.left() + 44.0 + w::label_in(p, Rect::from_min_max(pos2(rect.left() + 44.0, rect.top()), rect.max - vec2(12.0, 0.0)), label, font, c.on_surface);
    w::label_in(p, Rect::from_min_max(pos2(end + 12.0, rect.top()), rect.max - vec2(14.0, 0.0)), detail, theme::body(12.5), c.on_surface_variant);
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

fn settings_window_id() -> ViewportId {
    ViewportId::from_hash_of("settings")
}

/// A small piece of Spoon in the given colors: a toolbar button, a few commits with
/// their graph and ref chips, and a diff. `in_use` marks the mode showing right now.
fn paint_preview(p: &Painter, rect: Rect, c: &Colors, label: &str, in_use: bool, corner: CornerRadius) {
    const ROW: f32 = 24.0;
    let p = p.with_clip_rect(rect);
    p.rect_filled(rect, corner, c.surface_container);
    let inner = rect.shrink2(vec2(16.0, 14.0));

    let mid = inner.top() + 14.0;
    let end = p.text(pos2(inner.left() + 4.0, mid), Align2::LEFT_CENTER, label, theme::emph(13.5), c.on_surface).right();
    if in_use {
        w::chip(&p, pos2(end + 10.0, mid), ic::CHECK, "In use", c.primary_container, c.on_primary_container);
    }
    let push = Rect::from_min_max(pos2(inner.right() - 74.0, mid - 13.0), pos2(inner.right(), mid + 13.0));
    p.rect_filled(push, w::radius(13.0), c.primary);
    p.text(push.center(), Align2::CENTER_CENTER, "Push 2", theme::emph(11.5), c.on_primary);
    p.text(pos2(push.left() - 14.0, mid), Align2::RIGHT_CENTER, "Pull", theme::emph(11.5), c.primary);

    // History: lane, ref chip, subject. The third commit is the picked one.
    let commits: [(usize, Option<(&str, &str, Color32, Color32)>, &str); 4] = [
        (0, Some((ic::CHECK, "main", c.primary, c.on_primary)), "feat: season the soup"),
        (1, Some((ic::BRANCH, "fix/lid-rattle", c.secondary_container, c.on_secondary_container)), "fix: lid rattles on a full pot"),
        (0, None, "docs: tomato soup recipe"),
        (0, Some((ic::TAG, "v1.0", c.tertiary_container, c.on_tertiary_container)), "feat: add pot model"),
    ];
    let list = Rect::from_min_size(pos2(inner.left(), inner.top() + 36.0), vec2(inner.width(), commits.len() as f32 * ROW + 12.0));
    p.rect_filled(list, w::radius(16.0), c.surface);
    let dot = |lane: usize, row: usize| pos2(list.left() + 18.0 + lane as f32 * 14.0, list.top() + 6.0 + (row as f32 + 0.5) * ROW);
    let picked = Rect::from_min_size(pos2(list.left() + 4.0, list.top() + 6.0 + 2.0 * ROW), vec2(list.width() - 8.0, ROW));
    p.rect_filled(picked, w::radius(ROW / 2.0), c.secondary_container);
    p.line_segment([dot(0, 0), dot(0, 3)], Stroke::new(2.0, c.lanes[0]));
    p.line_segment([dot(1, 1), dot(1, 2)], Stroke::new(2.0, c.lanes[1]));
    p.line_segment([dot(1, 2), dot(0, 3)], Stroke::new(2.0, c.lanes[1]));
    for (row, (lane, chip, subject)) in commits.into_iter().enumerate() {
        let at = dot(lane, row);
        p.circle_filled(at, 5.5, if row == 2 { c.secondary_container } else { c.surface });
        p.circle_filled(at, 4.0, c.lanes[lane]);
        let mut x = list.left() + 46.0;
        if let Some((icon, name, fill, fg)) = chip {
            x += w::chip(&p, pos2(x, at.y), icon, name, fill, fg) + 6.0;
        }
        let (font, fg) = match row {
            0 => (theme::emph(12.0), c.on_surface),
            2 => (theme::body(12.0), c.on_secondary_container),
            _ => (theme::body(12.0), c.on_surface),
        };
        w::label_in(&p, Rect::from_min_max(pos2(x, at.y - ROW / 2.0), pos2(list.right() - 10.0, at.y + ROW / 2.0)), subject, font, fg);
    }

    // Diff: one line of context, one taken out, one put in.
    let diff = Rect::from_min_max(pos2(inner.left(), list.bottom() + 8.0), inner.max);
    p.rect_filled(diff, w::radius(16.0), c.surface);
    let p = p.with_clip_rect(diff.shrink2(vec2(0.0, 6.0)));
    let lines = [(' ', "pub fn new(name: &str, servings: u32) -> Self {"), ('-', "    Self { name, servings: 4 }"), ('+', "    Self { name, servings, seasoned: false }")];
    for (index, (sign, text)) in lines.into_iter().enumerate() {
        let line = Rect::from_min_size(pos2(diff.left(), diff.top() + 7.0 + index as f32 * 18.0), vec2(diff.width(), 18.0));
        let (fill, mark) = match sign {
            '-' => (c.diff_deleted, c.deleted),
            '+' => (c.diff_added, c.added),
            _ => (Color32::TRANSPARENT, c.on_surface_variant),
        };
        p.rect_filled(line, 0.0, fill);
        p.text(pos2(line.left() + 14.0, line.center().y), Align2::LEFT_CENTER, sign, theme::mono(11.0), mark);
        p.text(pos2(line.left() + 28.0, line.center().y), Align2::LEFT_CENTER, text, theme::mono(11.0), c.on_surface);
    }
}

impl eframe::App for App {
    /// Called on exit and now and then: eframe stores the window and egui's memory, we
    /// flush preferences. egui's memory must be kept too: it holds the zoom, which eframe
    /// needs before the window exists to restore its size in the right unit.
    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        if self.dirty {
            self.save_prefs();
        }
        if std::mem::take(&mut self.auto.unsaved)
            && let Err(reason) = self.auto.stats.save()
        {
            self.notice = Some((reason, true));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        #[cfg(all(windows, target_pointer_width = "64"))]
        crate::dpi_drag::guard_windows();
        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0.0, self.colors.surface_container);
        let bar = Rect::from_min_size(full.min, vec2(full.width(), 60.0));
        let body = Rect::from_min_max(pos2(full.left(), bar.bottom()), full.max);
        self.top_bar(ui, bar);
        match self.active.filter(|i| *i < self.repos.len()) {
            Some(index) => {
                // One layout for every tab: hand it to the tab shown, take back what it changed.
                let diff_tool = self.diff_tool();
                let repo = &mut self.repos[index];
                repo.diff_tool = diff_tool;
                repo.layout = self.prefs.layout;
                repo.ui(ui, body);
                self.dirty |= repo.layout != self.prefs.layout;
                self.prefs.layout = repo.layout;
            }
            None => self.welcome(ui, body),
        }
        for repo in &mut self.repos {
            repo.merge_window(&ctx);
        }
        self.clone_dialog(&ctx);
        self.settings_window(&ctx);
        if let Some((text, error)) = self.notice.clone() {
            let (_, dismissed) = w::snackbar(&ctx, "app-snackbar", &text, error, "");
            if dismissed {
                self.notice = None;
            }
        }
    }
}

// ---------------------------------------------------------------- pieces

/// Tab pill. Returns (clicked, close clicked).
fn tab(ui: &mut Ui, c: &Colors, icon: &str, label: &str, selected: bool, closable: bool) -> (bool, bool) {
    let font = if selected { theme::emph(13.5) } else { theme::body(13.5) };
    let label_w = w::text_width(ui.painter(), label, font.clone()).min(180.0);
    let close_w = if closable { 26.0 } else { 6.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(14.0 + 18.0 + 8.0 + label_w + close_w + 8.0, 40.0), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id.with("selected"), selected, 0.2);
    let hot = ui.rect_contains_pointer(rect);
    let p = ui.painter();
    let fill = Colors::state(c.surface_container, c.on_surface, if hot { 0.08 } else { 0.0 }).lerp_to_gamma(c.secondary_container, t);
    p.rect_filled(rect, w::radius(egui::lerp(shape::MEDIUM..=20.0, t)), fill);
    let fg = c.on_surface_variant.lerp_to_gamma(c.on_secondary_container, t);
    w::icon_at(p, pos2(rect.left() + 23.0, rect.center().y), icon, 18.0, fg);
    let text = Rect::from_min_size(pos2(rect.left() + 40.0, rect.top()), vec2(label_w, rect.height()));
    w::label_in(p, text, label, font, fg);
    let mut closed = false;
    if closable && (hot || selected) {
        let button = Rect::from_center_size(pos2(rect.right() - 18.0, rect.center().y), vec2(22.0, 22.0));
        closed = w::icon_btn(ic::CLOSE, "Close tab").size(22.0).show_at(ui, resp.id.with("close"), button).clicked();
    }
    (resp.on_hover_cursor(CursorIcon::PointingHand).clicked(), closed)
}

/// Source color swatch: a circle that morphs into a rounded square when selected.
fn swatch(ui: &mut Ui, c: &Colors, seed: [u8; 3], selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id.with("selected"), selected, 0.2);
    let color = Color32::from_rgb(seed[0], seed[1], seed[2]);
    let p = ui.painter();
    let corner = w::radius(egui::lerp(22.0..=13.0, t));
    p.rect_filled(rect.shrink(if resp.hovered() { 0.0 } else { 2.0 }), corner, color);
    if t > 0.0 {
        p.rect_stroke(rect.expand(3.0), w::radius(16.0), Stroke::new(2.0, c.primary.gamma_multiply(t)), StrokeKind::Inside);
        w::icon_at(p, rect.center(), ic::CHECK, 22.0, Color32::WHITE.gamma_multiply(t));
    }
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// Palette style tile: primary on top, secondary and tertiary below.
fn style_preview(ui: &mut Ui, c: &Colors, colors: &Colors, label: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(74.0, 92.0), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id.with("selected"), selected, 0.2);
    let p = ui.painter();
    let fill = Colors::state(c.surface_high, c.on_surface, if resp.hovered() { 0.08 } else { 0.0 }).lerp_to_gamma(c.secondary_container, t);
    p.rect_filled(rect, w::radius(shape::LARGE), fill);
    let center = pos2(rect.center().x, rect.top() + 36.0);
    let r = 24.0;
    p.circle_filled(center, r, colors.primary);
    let left = Rect::from_min_max(center - vec2(r, 0.0), center + vec2(0.0, r));
    p.with_clip_rect(left).circle_filled(center, r, colors.secondary_container);
    p.with_clip_rect(left.translate(vec2(r, 0.0))).circle_filled(center, r, colors.tertiary);
    let font = if selected { theme::emph(11.0) } else { theme::body(11.0) };
    let fg = c.on_surface_variant.lerp_to_gamma(c.on_secondary_container, t);
    p.text(pos2(rect.center().x, rect.bottom() - 15.0), Align2::CENTER_CENTER, label, font, fg);
    resp.on_hover_cursor(CursorIcon::PointingHand).clicked()
}
