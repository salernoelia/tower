use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Key, Modifiers,
    Pos2, Rect, Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{AppConfig, AppTheme, ViewMode};
use crate::contact_sheet::{self, PageSize, SheetOptions};
use crate::exporter::{self, ExportFormat, ExportOptions, MetaMode};
use crate::faces::{self, Faces};
use crate::library::{natural_cmp, Item, ItemId, Kind, Library};
use crate::loader::{ImageInfo, Job, Loader, Msg};
use crate::metadata::{inspect_file, FileMetadataReport};
use crate::ops::{self, ExtCase, RenameInput, RenamePreview, RenameSpec};
use crate::theme::{self, Palette};
use crate::updater::{spawn_self_update, spawn_update_check, UpdateEvent, UpdateStatus};

#[cfg(debug_assertions)]
#[path = "app/script.rs"]
mod script;

const UV: Rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
const THUMB_BUDGET: usize = 900;

// ---------------------------------------------------------------------------
// State types
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Slot {
    tex: Option<TextureHandle>,
    pending: bool,
    failed: bool,
    stale: bool,
    last_seen: u64,
}

#[derive(Default)]
struct Selection {
    ids: HashSet<ItemId>,
    anchor: Option<ItemId>,
    focus: Option<ItemId>,
}

impl Selection {
    fn only(&mut self, id: ItemId) {
        self.ids.clear();
        self.ids.insert(id);
        self.anchor = Some(id);
        self.focus = Some(id);
    }
    fn clear(&mut self) {
        self.ids.clear();
        self.anchor = None;
        self.focus = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RatingFilter {
    All,
    AtLeast(u8),
    Unrated,
    Rejected,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Tri {
    #[default]
    Any,
    Yes,
    No,
}

/// "Yes" holds for everyone in the photo; "No" is its complement (someone isn't),
/// so switching a toggle shows exactly what the other setting filtered out.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct PeopleFilter {
    smile: Tri,
    eyes: Tri,
}

impl PeopleFilter {
    const ANY: Self = Self { smile: Tri::Any, eyes: Tri::Any };
    const SMILING: Self = Self { smile: Tri::Yes, eyes: Tri::Any };

    fn label(self) -> Option<String> {
        let mut parts = Vec::new();
        match self.smile {
            Tri::Yes => parts.push("Smiling"),
            Tri::No => parts.push("Not smiling"),
            Tri::Any => {}
        }
        match self.eyes {
            Tri::Yes => parts.push("Eyes open"),
            Tri::No => parts.push("Eyes closed"),
            Tri::Any => {}
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn keep(self, faces: Option<&Faces>) -> bool {
        if self == Self::ANY {
            return true;
        }
        let Some(f) = faces else { return false };
        let n = f.count();
        let smile = match self.smile {
            Tri::Any => true,
            Tri::Yes => f.smiling() == n,
            Tri::No => f.smiling() < n,
        };
        let eyes = match self.eyes {
            Tri::Any => true,
            Tri::Yes => f.blinking() == 0,
            Tri::No => f.blinking() > 0,
        };
        n > 0 && smile && eyes
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Date,
    Modified,
    Size,
    Type,
    Reverse,
}

struct Trashed {
    item: Item,
    index: usize,
    at: Option<PathBuf>,
}

enum Undo {
    Order(Vec<ItemId>),
    Rename(Vec<(PathBuf, PathBuf)>),
    Rotate(Vec<ItemId>, bool),
    Time(Vec<ItemId>, i64),
    Rating(Vec<(ItemId, u8, bool)>),
    Trash(Vec<Trashed>),
}

struct Toast {
    text: String,
    undo: bool,
    reveal: Option<PathBuf>,
    at: Instant,
}

struct RenameDlg {
    ids: Vec<ItemId>,
    spec: RenameSpec,
    preview: Option<RenamePreview>,
    dirty: bool,
}

struct TimeDlg {
    ids: Vec<ItemId>,
    set_mode: bool,
    negative: bool,
    days: i64,
    hours: i64,
    minutes: i64,
    seconds: i64,
    target: String,
    first: Option<chrono::NaiveDateTime>,
    with_date: usize,
}

struct ExportDlg {
    ids: Vec<ItemId>,
    opts: ExportOptions,
}

struct SheetDlg {
    ids: Vec<ItemId>,
    opts: SheetOptions,
}

enum Dialog {
    Rename(RenameDlg),
    Time(TimeDlg),
    Export(ExportDlg),
    Sheet(SheetDlg),
}

enum TaskDone {
    Export {
        ok: usize,
        errors: Vec<String>,
        dest: PathBuf,
    },
    Sheet(Result<PathBuf, String>),
}

struct Task {
    label: &'static str,
    total: usize,
    done: Arc<AtomicUsize>,
    rx: Receiver<TaskDone>,
}

#[derive(Default)]
struct FilmState {
    id: Option<ItemId>,
    /// Screen points per texture pixel; None = fit.
    scale: Option<f32>,
    offset: Vec2,
}

/// What the sidebar loupe shows while the pointer is over the filmstrip image.
struct Loupe {
    id: ItemId,
    tex: TextureHandle,
    /// Pointer position in texture UV space.
    uv: Pos2,
    /// Screen pixels per texel inside the loupe.
    mag: f32,
}

struct Reorder {
    ids: Vec<ItemId>,
    /// Insertion index into the visible list.
    target: Option<usize>,
}

struct Marquee {
    start: Pos2,
    base: HashSet<ItemId>,
}

enum Cmd {
    OpenFolderDialog,
    OpenFolder(PathBuf),
    Refresh,
    CloseFolder,
    Rotate(bool),
    Trash,
    Undo,
    Rename,
    Time,
    Export,
    Sheet,
    Reveal,
    OpenExternal,
    OpenWith(&'static str),
    RateItem(ItemId, u8),
    Rating(u8),
    Reject,
    Sort(SortKey),
    View(ViewMode),
    SelectAll,
    Copy(String),
    InlineRename(ItemId, String),
    IndexFaces,
    StopFaces,
}

#[derive(Clone, Copy)]
struct GridGeo {
    pad: f32,
    gap: f32,
    cols: usize,
    cell_w: f32,
    img_h: f32,
    cap_h: f32,
    row_h: f32,
}

impl GridGeo {
    fn new(width: f32, tile: f32, names: bool) -> Self {
        let pad = 28.0;
        let gap = 18.0;
        let cols = (((width - 2.0 * pad + gap) / (tile + gap)).floor() as usize).max(1);
        let cell_w = ((width - 2.0 * pad - (cols as f32 - 1.0) * gap) / cols as f32).max(40.0);
        let img_h = (cell_w * 0.72).round();
        let cap_h = if names { 30.0 } else { 6.0 };
        Self {
            pad,
            gap,
            cols,
            cell_w,
            img_h,
            cap_h,
            row_h: img_h + cap_h + gap * 0.6,
        }
    }
    fn rows(&self, n: usize) -> usize {
        n.div_ceil(self.cols)
    }
    fn height(&self, n: usize) -> f32 {
        2.0 * self.pad + self.rows(n) as f32 * self.row_h
    }
    fn cell(&self, i: usize) -> Rect {
        let (row, col) = (i / self.cols, i % self.cols);
        Rect::from_min_size(
            pos2(
                self.pad + col as f32 * (self.cell_w + self.gap),
                self.pad + row as f32 * self.row_h,
            ),
            vec2(self.cell_w, self.img_h + self.cap_h),
        )
    }
    fn img_box(&self, i: usize) -> Rect {
        let c = self.cell(i);
        Rect::from_min_size(c.min, vec2(self.cell_w, self.img_h))
    }
    fn hit(&self, p: Pos2, n: usize) -> Option<usize> {
        let row = ((p.y - self.pad) / self.row_h).floor();
        let col = ((p.x - self.pad) / (self.cell_w + self.gap)).floor();
        if row < 0.0 || col < 0.0 || col as usize >= self.cols {
            return None;
        }
        let i = row as usize * self.cols + col as usize;
        (i < n && self.cell(i).contains(p)).then_some(i)
    }
    fn insertion(&self, p: Pos2, n: usize) -> usize {
        let rows = self.rows(n).max(1);
        if p.y > self.pad + rows as f32 * self.row_h {
            return n;
        }
        let row = (((p.y - self.pad) / self.row_h).floor().max(0.0) as usize).min(rows - 1);
        let fx = (p.x - self.pad + self.gap / 2.0) / (self.cell_w + self.gap);
        let col = (fx.round().max(0.0) as usize).min(self.cols);
        (row * self.cols + col).min(n)
    }
    fn caret(&self, idx: usize, n: usize) -> Option<[Pos2; 2]> {
        if n == 0 {
            return None;
        }
        let (rect, left) = if idx < n {
            (self.img_box(idx), true)
        } else {
            (self.img_box(n - 1), false)
        };
        let x = if left {
            rect.left() - self.gap / 2.0
        } else {
            rect.right() + self.gap / 2.0
        };
        Some([pos2(x, rect.top() - 4.0), pos2(x, rect.bottom() + 4.0)])
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

pub struct TowerApp {
    config: AppConfig,
    lib: Library,
    sel: Selection,
    view_ids: Vec<ItemId>,
    filter: RatingFilter,
    people: PeopleFilter,
    face_job: Option<faces::Indexer>,
    loupe: Option<Loupe>,
    slots: HashMap<ItemId, Slot>,
    fulls: HashMap<ItemId, TextureHandle>,
    full_errors: HashMap<ItemId, String>,
    loader: Loader,
    frame: u64,
    film: FilmState,
    grid_cols: usize,
    scroll_to_focus: bool,
    reorder: Option<Reorder>,
    marquee: Option<Marquee>,
    meta_for: Option<ItemId>,
    meta: Option<FileMetadataReport>,
    meta_rx: Option<Receiver<(ItemId, Result<FileMetadataReport, String>)>>,
    meta_filter: String,
    inline_rename: Option<(ItemId, String)>,
    dialog: Option<Dialog>,
    task: Option<Task>,
    undo: Vec<Undo>,
    toast: Option<Toast>,
    cmds: Vec<Cmd>,
    update_status: UpdateStatus,
    update_rx: Receiver<UpdateEvent>,
    update_tx: mpsc::Sender<UpdateEvent>,
    applied_theme: Option<AppTheme>,
    was_focused: bool,
    last_save: Instant,
    title: String,
    #[cfg(debug_assertions)]
    script: Option<script::Script>,
}

impl TowerApp {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<PathBuf>) -> Self {
        theme::install(&cc.egui_ctx);
        let config = AppConfig::load();
        let (update_tx, update_rx) = mpsc::channel();
        spawn_update_check(update_tx.clone());

        let mut app = Self {
            lib: Library::default(),
            sel: Selection::default(),
            view_ids: Vec::new(),
            filter: RatingFilter::All,
            people: PeopleFilter::ANY,
            face_job: None,
            loupe: None,
            slots: HashMap::new(),
            fulls: HashMap::new(),
            full_errors: HashMap::new(),
            loader: Loader::new(cc.egui_ctx.clone()),
            frame: 0,
            film: FilmState::default(),
            grid_cols: 1,
            scroll_to_focus: false,
            reorder: None,
            marquee: None,
            meta_for: None,
            meta: None,
            meta_rx: None,
            meta_filter: String::new(),
            inline_rename: None,
            dialog: None,
            task: None,
            undo: Vec::new(),
            toast: None,
            cmds: Vec::new(),
            update_status: UpdateStatus::Checking,
            update_rx,
            update_tx,
            applied_theme: None,
            was_focused: true,
            last_save: Instant::now(),
            title: String::new(),
            #[cfg(debug_assertions)]
            script: script::Script::from_env(),
            config,
        };

        // Without an argument Tower starts on the quick-access screen.
        if let Some(path) = initial {
            if path.is_dir() {
                app.open_folder(&path, None);
            } else if let Some(parent) = path.parent() {
                let parent = parent.to_path_buf();
                app.open_folder(&parent, Some(&path));
            }
        }
        app
    }

    // ----- folder -----------------------------------------------------------

    fn open_folder(&mut self, dir: &Path, select: Option<&Path>) {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        self.lib.close();
        self.loader.clear();
        self.face_job = None;
        self.people = PeopleFilter::ANY;
        self.slots.clear();
        self.fulls.clear();
        self.full_errors.clear();
        self.sel.clear();
        self.undo.clear();
        self.film = FilmState::default();
        self.meta_for = None;
        self.meta = None;
        if let Err(e) = self.lib.open(&dir) {
            self.notify(format!("Could not open {}: {e}", dir.display()));
            return;
        }
        self.config.push_recent(dir.clone());
        let _ = self.config.save();
        let jobs: Vec<Job> = self
            .lib
            .items
            .iter()
            .filter(|i| i.kind.is_visual())
            .map(job_for)
            .collect();
        self.loader.request_infos(jobs);
        if let Some(p) = select {
            if let Some(it) = self.lib.items.iter().find(|i| i.path == p) {
                self.sel.only(it.id);
                self.scroll_to_focus = true;
            }
        }
    }

    fn refresh(&mut self) {
        if let Some(added) = self.lib.rescan() {
            let live: HashSet<ItemId> = self.lib.items.iter().map(|i| i.id).collect();
            self.sel.ids.retain(|id| live.contains(id));
            if self.sel.focus.is_some_and(|f| !live.contains(&f)) {
                self.sel.focus = self.sel.ids.iter().next().copied();
            }
            let mut stale = Vec::new();
            for it in &self.lib.items {
                if it.info.is_none() && it.kind.is_visual() && !added.contains(&it.id) {
                    stale.push(it.id);
                }
            }
            for id in stale {
                self.invalidate(id);
            }
            let jobs = self
                .lib
                .items
                .iter()
                .filter(|i| added.contains(&i.id) && i.kind.is_visual())
                .map(job_for)
                .collect();
            self.loader.request_infos(jobs);
        }
    }

    fn compute_view(&mut self) {
        let filter = self.filter;
        let people = self.people;
        self.view_ids = self
            .lib
            .items
            .iter()
            .filter(|it| match filter {
                RatingFilter::All => true,
                RatingFilter::AtLeast(n) => it.rating >= n && !it.rejected,
                RatingFilter::Unrated => it.rating == 0 && !it.rejected,
                RatingFilter::Rejected => it.rejected,
            })
            .filter(|it| people.keep(it.faces.as_ref()))
            .map(|it| it.id)
            .collect();
    }

    fn selected_in_order(&self) -> Vec<ItemId> {
        self.lib
            .items
            .iter()
            .filter(|it| self.sel.ids.contains(&it.id))
            .map(|it| it.id)
            .collect()
    }

    /// Selection, or the focused item when nothing is selected.
    fn targets(&self) -> Vec<ItemId> {
        let s = self.selected_in_order();
        if s.is_empty() {
            self.sel.focus.into_iter().collect()
        } else {
            s
        }
    }

    fn notify(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            undo: false,
            reveal: None,
            at: Instant::now(),
        });
    }

    fn notify_undo(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            undo: true,
            reveal: None,
            at: Instant::now(),
        });
    }

    /// Content changed on disk: refresh stats and reload thumbnail/preview/metadata.
    fn invalidate(&mut self, id: ItemId) {
        if let Some(it) = self.lib.get_mut(id) {
            it.restat();
            it.info = None;
            let job = job_for(it);
            if it.kind.is_visual() {
                self.loader.request_infos(vec![job]);
            }
        }
        self.loader.forget_thumb(id);
        if let Some(slot) = self.slots.get_mut(&id) {
            slot.stale = true;
            slot.pending = false;
            slot.failed = false;
        }
        self.fulls.remove(&id);
        self.full_errors.remove(&id);
        if self.meta_for == Some(id) {
            self.meta_for = None;
        }
    }

    // ----- faces ----------------------------------------------------------------

    /// Top-bar control: a button to start, live progress while running.
    fn faces_control(&mut self, ui: &mut egui::Ui, p: Palette) {
        if !faces::SUPPORTED {
            return;
        }
        if let Some(job) = &self.face_job {
            let (done, total) = (job.progress(), job.total);
            // Fixed width so the changing count never moves anything else.
            let digits = total.to_string().len() as f32;
            let w = 48.0 + digits * 2.0 * 8.0;
            let (r, _) = ui.allocate_exact_size(vec2(w, 18.0), Sense::hover());
            ui.painter().text(
                r.left_center(),
                Align2::LEFT_CENTER,
                format!("Faces {done} / {total}"),
                FontId::proportional(13.0),
                p.weak,
            );
            ui.add_space(6.0);
            let (r, _) = ui.allocate_exact_size(vec2(72.0, 4.0), Sense::hover());
            ui.painter().rect_filled(r, CornerRadius::same(2), p.faint);
            let frac = if total == 0 { 0.0 } else { done as f32 / total as f32 };
            let mut fill = r;
            fill.set_width(r.width() * frac);
            ui.painter().rect_filled(fill, CornerRadius::same(2), p.text);
            ui.add_space(6.0);
            if ui
                .button(egui::RichText::new("Stop").color(p.weak))
                .on_hover_text("Stop finding faces; found results are kept")
                .clicked()
            {
                self.cmds.push(Cmd::StopFaces);
            }
            return;
        }
        let left = self.unindexed_faces();
        if left == 0 {
            return;
        }
        let some = self.lib.items.iter().any(|i| i.faces.is_some());
        let label = if some { format!("Find faces ({left} new)") } else { "Find faces".to_string() };
        if ui
            .button(label)
            .on_hover_text("Detect faces, smiles and closed eyes on this Mac, then filter by them")
            .clicked()
        {
            self.cmds.push(Cmd::IndexFaces);
        }
    }

    fn unindexed_faces(&self) -> usize {
        self.lib.items.iter().filter(|i| i.kind.is_visual() && i.faces.is_none()).count()
    }

    fn start_face_index(&mut self, ctx: &egui::Context) {
        if !faces::SUPPORTED || self.face_job.is_some() {
            return;
        }
        // Visible order first so the top of the grid fills in first.
        let jobs: Vec<_> = self
            .view_ids
            .iter()
            .filter_map(|id| self.lib.get(*id))
            .chain(self.lib.items.iter())
            .filter(|i| i.kind.is_visual() && i.faces.is_none())
            .map(|i| (i.id, i.path.clone(), i.kind))
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let jobs: Vec<_> = jobs.into_iter().filter(|j| seen.insert(j.0)).collect();
        if jobs.is_empty() {
            return;
        }
        self.face_job = Some(faces::Indexer::start(jobs, ctx.clone()));
    }

    fn poll_faces(&mut self) {
        let Some(job) = &self.face_job else { return };
        let mut got = Vec::new();
        while let Ok(r) = job.rx.try_recv() {
            got.push(r);
        }
        let finished = job.progress() >= job.total;
        for (id, res) in got {
            if let Some(it) = self.lib.get_mut(id) {
                // A failed image counts as "no faces" so it is not retried forever.
                it.faces = Some(res.unwrap_or_default());
                self.lib.dirty = true;
            }
        }
        if finished {
            self.face_job = None;
            let indexed: Vec<&Faces> = self.lib.items.iter().filter_map(|i| i.faces.as_ref()).collect();
            let with = indexed.iter().filter(|f| f.count() > 0).count();
            let happy = indexed.iter().filter(|f| PeopleFilter::SMILING.keep(Some(f))).count();
            self.notify(format!(
                "Faces in {with} of {} photos, everyone smiling in {happy}",
                indexed.len()
            ));
            self.lib.save();
        }
    }

    // ----- background results -------------------------------------------------

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.loader.rx.try_recv() {
            match msg {
                Msg::Info { id, info } => {
                    if let Some(it) = self.lib.get_mut(id) {
                        it.info = Some(info);
                    }
                }
                Msg::Thumb { id, image, info } => {
                    if self.lib.get(id).is_none() {
                        continue;
                    }
                    if let Some(it) = self.lib.get_mut(id) {
                        if it.info.is_none() {
                            it.info = Some(info);
                        }
                    }
                    let tex = ctx.load_texture(format!("t{id}"), image, TextureOptions::LINEAR);
                    let slot = self.slots.entry(id).or_default();
                    slot.tex = Some(tex);
                    slot.pending = false;
                    slot.stale = false;
                    slot.failed = false;
                }
                Msg::ThumbFailed { id } => {
                    let slot = self.slots.entry(id).or_default();
                    slot.pending = false;
                    slot.failed = true;
                    slot.stale = false;
                }
                Msg::Full { id, image } => {
                    if self.lib.get(id).is_none() {
                        continue;
                    }
                    let tex = ctx.load_texture(format!("f{id}"), image, TextureOptions::LINEAR);
                    self.fulls.insert(id, tex);
                    if self.fulls.len() > 5 {
                        let keep = self.film_wanted();
                        self.fulls.retain(|k, _| keep.contains(k));
                    }
                }
                Msg::FullFailed { id, error } => {
                    self.full_errors.insert(id, error);
                }
            }
        }

        self.poll_faces();

        if let Some(rx) = &self.meta_rx {
            if let Ok((id, res)) = rx.try_recv() {
                if self.meta_for == Some(id) {
                    self.meta = res.ok();
                }
                self.meta_rx = None;
            }
        }

        let mut finished = None;
        if let Some(task) = &self.task {
            if let Ok(done) = task.rx.try_recv() {
                finished = Some(done);
            } else {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
        }
        if let Some(done) = finished {
            self.task = None;
            match done {
                TaskDone::Export { ok, errors, dest } => {
                    let mut text = format!("Exported {ok} {}", plural(ok, "file", "files"));
                    if !errors.is_empty() {
                        text.push_str(&format!(", {} failed: {}", errors.len(), errors[0]));
                    }
                    self.toast = Some(Toast {
                        text,
                        undo: false,
                        reveal: Some(dest),
                        at: Instant::now(),
                    });
                }
                TaskDone::Sheet(Ok(path)) => {
                    self.toast = Some(Toast {
                        text: "Contact sheet saved".into(),
                        undo: false,
                        reveal: Some(path),
                        at: Instant::now(),
                    });
                }
                TaskDone::Sheet(Err(e)) => self.notify(format!("Contact sheet failed: {e}")),
            }
        }

        while let Ok(ev) = self.update_rx.try_recv() {
            self.update_status = match ev {
                UpdateEvent::UpdateAvailable {
                    version,
                    html_url,
                    download_url,
                } => UpdateStatus::Available {
                    version,
                    html_url,
                    download_url,
                },
                UpdateEvent::UpToDate => UpdateStatus::UpToDate,
                UpdateEvent::CheckFailed(e) => UpdateStatus::Failed(e),
                UpdateEvent::UpdateApplied => UpdateStatus::Applied,
                UpdateEvent::InstallFailed(e) => UpdateStatus::Failed(e),
            };
        }
    }

    fn request_meta(&mut self) {
        let single = if self.sel.ids.len() <= 1 { self.sel.focus } else { None };
        if single == self.meta_for {
            return;
        }
        self.meta_for = single;
        self.meta = None;
        self.meta_rx = None;
        if let Some(it) = single.and_then(|id| self.lib.get(id)) {
            let (tx, rx) = mpsc::channel();
            let path = it.path.clone();
            let id = it.id;
            let hashes = self.config.calculate_hashes;
            std::thread::spawn(move || {
                let _ = tx.send((id, inspect_file(&path, hashes)));
            });
            self.meta_rx = Some(rx);
        }
    }

    /// Selected images shown side by side in the filmstrip viewer.
    fn compare_ids(&self) -> Vec<ItemId> {
        if self.sel.ids.len() < 2 {
            return Vec::new();
        }
        self.lib
            .items
            .iter()
            .filter(|i| self.sel.ids.contains(&i.id) && i.kind.is_visual() && self.view_ids.contains(&i.id))
            .map(|i| i.id)
            .collect()
    }

    fn film_wanted(&self) -> Vec<ItemId> {
        let multi = self.compare_ids();
        if multi.len() > 1 {
            // Full-size previews only pay off when few images share the screen.
            return if multi.len() <= 4 { multi } else { Vec::new() };
        }
        let Some(focus) = self.sel.focus else {
            return Vec::new();
        };
        let mut out = vec![focus];
        if let Some(pos) = self.view_ids.iter().position(|i| *i == focus) {
            if let Some(n) = self.view_ids.get(pos + 1) {
                out.push(*n);
            }
            if pos > 0 {
                out.push(self.view_ids[pos - 1]);
            }
        }
        out
    }

    fn update_full_requests(&mut self) {
        if self.config.view != ViewMode::Film {
            return;
        }
        let jobs: Vec<Job> = self
            .film_wanted()
            .into_iter()
            .filter(|id| !self.fulls.contains_key(id) && !self.full_errors.contains_key(id))
            .filter_map(|id| self.lib.get(id))
            .filter(|it| it.kind.is_visual())
            .map(job_for)
            .collect();
        self.loader.want_full(jobs);
    }

    /// Marks a thumbnail as needed this frame; queues it when missing.
    fn touch(&mut self, id: ItemId, wanted: &mut Vec<Job>) -> Option<TextureHandle> {
        let frame = self.frame;
        let slot = self.slots.entry(id).or_default();
        slot.last_seen = frame;
        if (slot.tex.is_none() || slot.stale) && !slot.pending && !slot.failed {
            if let Some(it) = self.lib.items.iter().find(|i| i.id == id) {
                if it.kind.is_visual() {
                    slot.pending = true;
                    wanted.push(job_for(it));
                }
            }
        }
        slot.tex.clone()
    }

    fn evict_thumbs(&mut self) {
        let ready = self.slots.values().filter(|s| s.tex.is_some()).count();
        if ready <= THUMB_BUDGET {
            return;
        }
        let mut seen: Vec<(u64, ItemId)> = self
            .slots
            .iter()
            .filter(|(_, s)| s.tex.is_some() && s.last_seen + 2 < self.frame)
            .map(|(id, s)| (s.last_seen, *id))
            .collect();
        seen.sort();
        for (_, id) in seen.into_iter().take(ready - THUMB_BUDGET * 3 / 4) {
            if let Some(s) = self.slots.get_mut(&id) {
                s.tex = None;
            }
        }
    }

    // ----- selection & navigation ---------------------------------------------

    fn click_select(&mut self, id: ItemId, mods: Modifiers) {
        if mods.shift {
            let anchor = self.sel.anchor.unwrap_or(id);
            let a = self.view_ids.iter().position(|i| *i == anchor);
            let b = self.view_ids.iter().position(|i| *i == id);
            if let (Some(a), Some(b)) = (a, b) {
                if !mods.command {
                    self.sel.ids.clear();
                }
                let (lo, hi) = (a.min(b), a.max(b));
                self.sel.ids.extend(self.view_ids[lo..=hi].iter().copied());
                self.sel.focus = Some(id);
                return;
            }
        }
        if mods.command {
            if !self.sel.ids.remove(&id) {
                self.sel.ids.insert(id);
                self.sel.focus = Some(id);
            } else if self.sel.focus == Some(id) {
                self.sel.focus = self.sel.ids.iter().next().copied();
            }
            self.sel.anchor = Some(id);
            return;
        }
        self.sel.only(id);
    }

    fn step(&mut self, delta: isize, extend: bool) {
        if self.view_ids.is_empty() {
            return;
        }
        let cur = self
            .sel
            .focus
            .and_then(|f| self.view_ids.iter().position(|i| *i == f));
        let next = match cur {
            None => 0,
            Some(c) => (c as isize + delta).clamp(0, self.view_ids.len() as isize - 1) as usize,
        };
        let id = self.view_ids[next];
        if extend {
            self.click_select(id, Modifiers::SHIFT);
        } else {
            self.sel.only(id);
        }
        self.scroll_to_focus = true;
    }

    // ----- commands ----------------------------------------------------------

    fn run_cmds(&mut self, ctx: &egui::Context) {
        let cmds = std::mem::take(&mut self.cmds);
        for cmd in cmds {
            match cmd {
                Cmd::OpenFolderDialog => {
                    let mut d = rfd::FileDialog::new();
                    if let Some(dir) = &self.lib.dir {
                        d = d.set_directory(dir);
                    }
                    if let Some(dir) = d.pick_folder() {
                        self.open_folder(&dir, None);
                    }
                }
                Cmd::OpenFolder(dir) => self.open_folder(&dir, None),
                Cmd::Refresh => self.refresh(),
                Cmd::IndexFaces => self.start_face_index(ctx),
                Cmd::StopFaces => {
                    if let Some(job) = self.face_job.take() {
                        self.notify(format!("Face search stopped at {} of {}", job.progress(), job.total));
                    }
                }
                Cmd::CloseFolder => {
                    self.face_job = None;
                    self.people = PeopleFilter::ANY;
                    self.lib.close();
                    self.loader.clear();
                    self.slots.clear();
                    self.fulls.clear();
                    self.sel.clear();
                    self.undo.clear();
                    self.meta_for = None;
                    self.meta = None;
                }
                Cmd::Rotate(cw) => self.rotate(cw),
                Cmd::Trash => self.trash(),
                Cmd::Undo => self.undo(),
                Cmd::Rename => self.open_rename(),
                Cmd::Time => self.open_time(),
                Cmd::Export => {
                    let ids: Vec<ItemId> = self.visual_targets();
                    if !ids.is_empty() {
                        self.dialog = Some(Dialog::Export(ExportDlg {
                            ids,
                            opts: self.config.export.clone(),
                        }));
                    }
                }
                Cmd::Sheet => {
                    let mut ids = self.visual_targets();
                    if ids.len() <= 1 {
                        ids = self
                            .view_ids
                            .iter()
                            .copied()
                            .filter(|id| self.lib.get(*id).is_some_and(|i| i.kind.is_visual()))
                            .collect();
                    }
                    if !ids.is_empty() {
                        let mut opts = self.config.sheet.clone();
                        opts.title = self.folder_name();
                        self.dialog = Some(Dialog::Sheet(SheetDlg { ids, opts }));
                    }
                }
                Cmd::Reveal => {
                    if let Some(it) = self.sel.focus.and_then(|id| self.lib.get(id)) {
                        let _ = exporter::reveal_file_in_finder(&it.path);
                    }
                }
                Cmd::OpenExternal => {
                    if let Some(it) = self.sel.focus.and_then(|id| self.lib.get(id)) {
                        let _ = exporter::open_file_in_default_app(&it.path);
                    }
                }
                Cmd::OpenWith(app) => {
                    let paths: Vec<PathBuf> = self
                        .visual_targets()
                        .into_iter()
                        .filter_map(|id| self.lib.get(id).map(|i| i.path.clone()))
                        .collect();
                    if !paths.is_empty() {
                        if let Err(e) = exporter::open_with(app, &paths) {
                            self.notify(e);
                        }
                    }
                }
                Cmd::RateItem(id, n) => {
                    if let Some(it) = self.lib.get_mut(id) {
                        let prev = (it.id, it.rating, it.rejected);
                        it.rating = n;
                        it.rejected = false;
                        self.lib.dirty = true;
                        self.undo.push(Undo::Rating(vec![prev]));
                    }
                }
                Cmd::Rating(n) => self.set_rating(Some(n), None),
                Cmd::Reject => {
                    let ids = self.targets();
                    let all = ids
                        .iter()
                        .all(|id| self.lib.get(*id).is_some_and(|i| i.rejected));
                    self.set_rating(None, Some(!all));
                }
                Cmd::Sort(key) => self.sort(key),
                Cmd::View(v) => {
                    self.config.view = v;
                    self.scroll_to_focus = true;
                    if v == ViewMode::Film && self.sel.focus.is_none() {
                        if let Some(first) = self.view_ids.first().copied() {
                            self.sel.only(first);
                        }
                    }
                    let _ = self.config.save();
                }
                Cmd::SelectAll => {
                    self.sel.ids = self.view_ids.iter().copied().collect();
                    if self.sel.focus.is_none() {
                        self.sel.focus = self.view_ids.first().copied();
                    }
                }
                Cmd::Copy(text) => {
                    ctx.copy_text(text);
                    self.notify("Copied");
                }
                Cmd::InlineRename(id, name) => self.rename_single(id, name),
            }
        }
    }

    fn visual_targets(&self) -> Vec<ItemId> {
        self.targets()
            .into_iter()
            .filter(|id| self.lib.get(*id).is_some_and(|i| i.kind.is_visual()))
            .collect()
    }

    fn folder_name(&self) -> String {
        self.lib
            .dir
            .as_ref()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    fn sort(&mut self, key: SortKey) {
        let before = self.lib.order();
        match key {
            SortKey::Name => self.lib.items.sort_by(|a, b| natural_cmp(&a.name, &b.name)),
            SortKey::Date => self.lib.items.sort_by(|a, b| {
                a.date().cmp(&b.date()).then_with(|| natural_cmp(&a.name, &b.name))
            }),
            SortKey::Modified => self.lib.items.sort_by_key(|i| i.modified),
            SortKey::Size => self.lib.items.sort_by_key(|i| std::cmp::Reverse(i.size)),
            SortKey::Type => self
                .lib
                .items
                .sort_by(|a, b| a.ext.cmp(&b.ext).then_with(|| natural_cmp(&a.name, &b.name))),
            SortKey::Reverse => self.lib.items.reverse(),
        }
        if self.lib.order() != before {
            self.lib.dirty = true;
            self.undo.push(Undo::Order(before));
            self.notify_undo("Order changed");
        }
    }

    fn set_rating(&mut self, rating: Option<u8>, reject: Option<bool>) {
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        let mut prev = Vec::new();
        for id in &ids {
            if let Some(it) = self.lib.get_mut(*id) {
                prev.push((it.id, it.rating, it.rejected));
                if let Some(r) = rating {
                    it.rating = r;
                    it.rejected = false;
                }
                if let Some(r) = reject {
                    it.rejected = r;
                }
            }
        }
        self.lib.dirty = true;
        self.undo.push(Undo::Rating(prev));
    }

    fn rotate(&mut self, cw: bool) {
        let ids = self.visual_targets();
        if ids.is_empty() {
            return;
        }
        let mut done = Vec::new();
        let mut err = None;
        for id in &ids {
            let Some(path) = self.lib.get(*id).map(|i| i.path.clone()) else { continue };
            match ops::rotate(&path, cw) {
                Ok(()) => done.push(*id),
                Err(e) => {
                    err.get_or_insert(format!("{}: {e}", file_name(&path)));
                }
            }
        }
        for id in &done {
            self.invalidate(*id);
        }
        if !done.is_empty() {
            self.undo.push(Undo::Rotate(done.clone(), cw));
        }
        match err {
            Some(e) if done.is_empty() => self.notify(e),
            Some(e) => self.notify_undo(format!("Rotated {}, skipped some. {e}", done.len())),
            None => self.notify_undo(format!(
                "Rotated {} {}",
                done.len(),
                plural(done.len(), "image", "images")
            )),
        }
    }

    fn trash(&mut self) {
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        let next_focus = {
            let set: HashSet<ItemId> = ids.iter().copied().collect();
            let pos = self
                .sel
                .focus
                .and_then(|f| self.view_ids.iter().position(|i| *i == f))
                .unwrap_or(0);
            self.view_ids[pos..]
                .iter()
                .chain(self.view_ids[..pos].iter().rev())
                .find(|i| !set.contains(i))
                .copied()
        };
        let mut trashed = Vec::new();
        let mut err = None;
        for id in ids {
            let Some(path) = self.lib.get(id).map(|i| i.path.clone()) else { continue };
            match ops::trash(&path) {
                Ok(at) => {
                    if let Some((index, item)) = self.lib.remove(id) {
                        self.slots.remove(&id);
                        self.fulls.remove(&id);
                        trashed.push(Trashed { item, index, at });
                    }
                }
                Err(e) => {
                    err.get_or_insert(e);
                }
            }
        }
        self.sel.clear();
        if let Some(f) = next_focus {
            self.sel.only(f);
            self.scroll_to_focus = true;
        }
        let n = trashed.len();
        if n > 0 {
            self.undo.push(Undo::Trash(trashed));
        }
        match err {
            Some(e) => self.notify(format!("Moved {n} to Trash. Failed: {e}")),
            None => self.notify_undo(format!("Moved {n} {} to Trash", plural(n, "file", "files"))),
        }
    }

    fn undo(&mut self) {
        let Some(op) = self.undo.pop() else {
            self.notify("Nothing to undo");
            return;
        };
        match op {
            Undo::Order(order) => {
                self.lib.set_order(&order);
                self.notify("Order restored");
            }
            Undo::Rating(prev) => {
                for (id, r, rej) in prev {
                    if let Some(it) = self.lib.get_mut(id) {
                        it.rating = r;
                        it.rejected = rej;
                    }
                }
                self.lib.dirty = true;
            }
            Undo::Rename(moves) => {
                let back: Vec<(PathBuf, PathBuf)> =
                    moves.iter().rev().map(|(f, t)| (t.clone(), f.clone())).collect();
                match ops::execute_moves(&back, false) {
                    Ok(_) => {
                        self.apply_moves(&back);
                        self.notify(format!("Restored {} names", back.len()));
                    }
                    Err(e) => self.notify(format!("Undo failed: {e}")),
                }
            }
            Undo::Rotate(ids, cw) => {
                for id in &ids {
                    if let Some(p) = self.lib.get(*id).map(|i| i.path.clone()) {
                        let _ = ops::rotate(&p, !cw);
                    }
                    self.invalidate(*id);
                }
                self.notify("Rotation undone");
            }
            Undo::Time(ids, secs) => {
                for id in &ids {
                    if let Some(p) = self.lib.get(*id).map(|i| i.path.clone()) {
                        let _ = ops::shift_time(&p, -secs);
                    }
                    self.invalidate(*id);
                }
                self.notify("Capture times restored");
            }
            Undo::Trash(list) => {
                let mut restored = 0;
                let mut err = None;
                for t in list.into_iter().rev() {
                    match ops::restore(t.at.as_deref(), &t.item.path) {
                        Ok(()) => {
                            let id = t.item.id;
                            self.lib.insert(t.index, t.item);
                            self.sel.ids.insert(id);
                            self.sel.focus = Some(id);
                            restored += 1;
                        }
                        Err(e) => {
                            err.get_or_insert(e);
                        }
                    }
                }
                match err {
                    Some(e) => self.notify(format!("Restored {restored}. {e}")),
                    None => self.notify(format!("Restored {restored} from Trash")),
                }
            }
        }
    }

    fn apply_moves(&mut self, moves: &[(PathBuf, PathBuf)]) {
        for (from, to) in moves {
            if let Some(it) = self.lib.items.iter_mut().find(|i| &i.path == from) {
                it.set_path(to.clone());
            }
        }
        self.lib.dirty = true;
        if let Some(id) = self.meta_for {
            if moves.iter().any(|(_, t)| self.lib.get(id).is_some_and(|i| &i.path == t)) {
                self.meta_for = None;
            }
        }
    }

    fn rename_single(&mut self, id: ItemId, new_name: String) {
        let Some(it) = self.lib.get(id) else { return };
        let new_name = new_name.trim().to_string();
        if new_name.is_empty() || new_name == it.name || new_name.contains(['/', '\\']) {
            return;
        }
        let from = it.path.clone();
        let to = from.with_file_name(&new_name);
        if to.exists() && !to.to_string_lossy().eq_ignore_ascii_case(&from.to_string_lossy()) {
            self.notify(format!("{new_name} already exists"));
            return;
        }
        match ops::execute_moves(&[(from, to)], true) {
            Ok(done) => {
                self.apply_moves(&done);
                self.undo.push(Undo::Rename(done));
                self.notify_undo(format!("Renamed to {new_name}"));
            }
            Err(e) => self.notify(e),
        }
    }

    fn ensure_infos(&mut self, ids: &[ItemId]) {
        for id in ids {
            if let Some(it) = self.lib.get_mut(*id) {
                if it.info.is_none() && it.kind.is_visual() {
                    it.info = Some(crate::loader::read_info(&it.path, it.kind));
                }
            }
        }
    }

    fn open_rename(&mut self) {
        let ids = self.targets();
        if ids.is_empty() {
            return;
        }
        self.ensure_infos(&ids);
        self.dialog = Some(Dialog::Rename(RenameDlg {
            ids,
            spec: self.config.rename.clone(),
            preview: None,
            dirty: true,
        }));
    }

    fn open_time(&mut self) {
        let ids = self.visual_targets();
        if ids.is_empty() {
            return;
        }
        self.ensure_infos(&ids);
        let first = ids.iter().find_map(|id| self.lib.get(*id).and_then(|i| i.taken()));
        let with_date = ids
            .iter()
            .filter(|id| self.lib.get(**id).and_then(|i| i.taken()).is_some())
            .count();
        self.dialog = Some(Dialog::Time(TimeDlg {
            ids,
            set_mode: false,
            negative: false,
            days: 0,
            hours: 1,
            minutes: 0,
            seconds: 0,
            target: first
                .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default(),
            first,
            with_date,
        }));
    }

    fn rename_inputs(&self, ids: &[ItemId]) -> Vec<RenameInput> {
        ids.iter()
            .filter_map(|id| self.lib.get(*id))
            .map(|it| RenameInput {
                path: it.path.clone(),
                taken: it.taken(),
                modified: it.modified,
                camera: it.info.as_ref().and_then(ImageInfo::camera),
            })
            .collect()
    }

    // ----- keyboard ------------------------------------------------------------

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() || self.dialog.is_some() {
            return;
        }
        let film = self.config.view == ViewMode::Film;
        let cols = if film { 1 } else { self.grid_cols.max(1) as isize };
        let mut cmds = Vec::new();
        let mut steps: Vec<(isize, bool)> = Vec::new();
        let mut zoom: Option<f32> = None;
        ctx.input_mut(|i| {
            let c = Modifiers::COMMAND;
            let cs = Modifiers::COMMAND | Modifiers::SHIFT;
            if i.consume_key(c, Key::O) {
                cmds.push(Cmd::OpenFolderDialog);
            }
            if i.consume_key(c, Key::W) {
                cmds.push(Cmd::CloseFolder);
            }
            if i.consume_key(c, Key::A) {
                cmds.push(Cmd::SelectAll);
            }
            if i.consume_key(c, Key::Z) {
                cmds.push(Cmd::Undo);
            }
            if i.consume_key(cs, Key::R) || i.consume_key(Modifiers::NONE, Key::F2) {
                cmds.push(Cmd::Rename);
            }
            if i.consume_key(c, Key::R) {
                cmds.push(Cmd::Refresh);
            }
            if i.consume_key(c, Key::E) {
                cmds.push(Cmd::Export);
            }
            if i.consume_key(c, Key::OpenBracket) {
                cmds.push(Cmd::Rotate(false));
            }
            if i.consume_key(c, Key::CloseBracket) {
                cmds.push(Cmd::Rotate(true));
            }
            if i.consume_key(c, Key::Backspace) || i.consume_key(Modifiers::NONE, Key::Delete) {
                cmds.push(Cmd::Trash);
            }
            if i.consume_key(c, Key::ArrowUp) {
                if let Some(parent) = self.lib.dir.as_ref().and_then(|d| d.parent()) {
                    cmds.push(Cmd::OpenFolder(parent.to_path_buf()));
                }
            }
            if i.consume_key(c, Key::Plus) || i.consume_key(c, Key::Equals) {
                zoom = Some(1.25);
            }
            if i.consume_key(c, Key::Minus) {
                zoom = Some(0.8);
            }
            if i.consume_key(c, Key::Num0) {
                zoom = Some(0.0);
            }
            if i.consume_key(c, Key::Num1) {
                cmds.push(Cmd::View(ViewMode::Grid));
            }
            if i.consume_key(c, Key::Num2) {
                cmds.push(Cmd::View(ViewMode::Film));
            }
            let plain = Modifiers::NONE;
            if i.consume_key(plain, Key::G) {
                cmds.push(Cmd::View(ViewMode::Grid));
            }
            if i.consume_key(plain, Key::F) {
                cmds.push(Cmd::View(ViewMode::Film));
            }
            if i.consume_key(plain, Key::Enter) || i.consume_key(plain, Key::Space) {
                cmds.push(Cmd::View(if film { ViewMode::Grid } else { ViewMode::Film }));
            }
            if i.consume_key(plain, Key::Escape) {
                if film {
                    cmds.push(Cmd::View(ViewMode::Grid));
                } else {
                    self.sel.clear();
                }
            }
            for (k, n) in [
                (Key::Num0, 0),
                (Key::Num1, 1),
                (Key::Num2, 2),
                (Key::Num3, 3),
                (Key::Num4, 4),
                (Key::Num5, 5),
            ] {
                if i.consume_key(plain, k) {
                    cmds.push(Cmd::Rating(n));
                }
            }
            if i.consume_key(plain, Key::A) {
                cmds.push(Cmd::OpenWith("Affinity"));
            }
            if i.consume_key(plain, Key::P) {
                cmds.push(Cmd::OpenWith("PhotoCraft"));
            }
            if i.consume_key(plain, Key::X) {
                cmds.push(Cmd::Reject);
            }
            // Shift variants first: plain patterns also match when Shift is held.
            for shift in [true, false] {
                let m = if shift { Modifiers::SHIFT } else { plain };
                if i.consume_key(m, Key::ArrowLeft) {
                    steps.push((-1, shift));
                }
                if i.consume_key(m, Key::ArrowRight) {
                    steps.push((1, shift));
                }
                if !film {
                    if i.consume_key(m, Key::ArrowUp) {
                        steps.push((-cols, shift));
                    }
                    if i.consume_key(m, Key::ArrowDown) {
                        steps.push((cols, shift));
                    }
                }
            }
        });
        for (d, shift) in steps {
            self.step(d, shift);
        }
        if let Some(z) = zoom {
            if film {
                if z == 0.0 {
                    self.film.scale = None;
                    self.film.offset = Vec2::ZERO;
                } else {
                    let fit = ctx.data(|d| d.get_temp::<f32>(Id::new("film_fit")));
                    let cur = self.film.scale.or(fit).unwrap_or(1.0);
                    self.film.scale = Some(cur * z);
                }
            } else if z != 0.0 {
                self.config.tile_size = (self.config.tile_size * z).clamp(90.0, 520.0);
            }
        }
        self.cmds.extend(cmds);
    }

    fn handle_drops(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(first) = dropped.first() {
            if first.is_dir() {
                self.open_folder(first, None);
            } else if let Some(parent) = first.parent() {
                let parent = parent.to_path_buf();
                if self.lib.dir.as_deref() != Some(parent.as_path()) {
                    self.open_folder(&parent, Some(first));
                } else if let Some(it) = self.lib.items.iter().find(|i| &i.path == first) {
                    self.sel.only(it.id);
                    self.scroll_to_focus = true;
                }
            }
        }
    }

    // ----- top bar ---------------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui, p: Palette) {
        // View switch, centered over the whole bar rather than the remaining space.
        if self.lib.dir.is_some() {
            let bar = ui.max_rect();
            let mut mid = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(Rect::from_center_size(bar.center(), vec2(120.0, bar.height())))
                    .layout(egui::Layout::left_to_right(Align::Center)),
            );
            mid.spacing_mut().item_spacing.x = 2.0;
            let film = self.config.view == ViewMode::Film;
            if segment(&mut mid, "Grid", !film, p).clicked() && film {
                self.cmds.push(Cmd::View(ViewMode::Grid));
            }
            if segment(&mut mid, "Film", film, p).clicked() && !film {
                self.cmds.push(Cmd::View(ViewMode::Film));
            }
        }
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let w = &mut ui.visuals_mut().widgets.inactive;
            w.bg_fill = Color32::TRANSPARENT;
            w.weak_bg_fill = Color32::TRANSPARENT;
            let label = if self.lib.dir.is_some() {
                self.folder_name()
            } else {
                "Tower".to_string()
            };
            ui.menu_button(egui::RichText::new(label).strong().size(14.0), |ui| {
                ui.set_min_width(240.0);
                if ui.button("Open Folder…").clicked() {
                    self.cmds.push(Cmd::OpenFolderDialog);
                    ui.close_menu();
                }
                if self.lib.dir.is_some() && ui.button("Close Folder  ⌘W").clicked() {
                    self.cmds.push(Cmd::CloseFolder);
                    ui.close_menu();
                }
                if let Some(dir) = self.lib.dir.clone() {
                    let subs = subfolders(&dir);
                    if !subs.is_empty() {
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .max_height(260.0)
                            .id_salt("subs")
                            .show(ui, |ui| {
                                for s in subs {
                                    let name = file_name(&s);
                                    if ui.button(name).clicked() {
                                        self.cmds.push(Cmd::OpenFolder(s));
                                        ui.close_menu();
                                    }
                                }
                            });
                    }
                    let parents: Vec<PathBuf> =
                        dir.ancestors().skip(1).take(6).map(Path::to_path_buf).collect();
                    if !parents.is_empty() {
                        ui.separator();
                        ui.label(egui::RichText::new("Enclosing").small().color(p.weak));
                        for a in parents {
                            let name = if a.parent().is_none() {
                                a.display().to_string()
                            } else {
                                file_name(&a)
                            };
                            if ui.button(name).clicked() {
                                self.cmds.push(Cmd::OpenFolder(a));
                                ui.close_menu();
                            }
                        }
                    }
                }
                let recents: Vec<PathBuf> = self
                    .config
                    .recent_folders
                    .iter()
                    .filter(|r| Some(*r) != self.lib.dir.as_ref() && r.is_dir())
                    .cloned()
                    .collect();
                if !recents.is_empty() {
                    ui.separator();
                    ui.label(egui::RichText::new("Recent").small().color(p.weak));
                    for r in recents {
                        if ui.button(file_name(&r)).on_hover_text(r.display().to_string()).clicked() {
                            self.cmds.push(Cmd::OpenFolder(r));
                            ui.close_menu();
                        }
                    }
                }
            });

            if self.lib.dir.is_some() {
                let total = self.view_ids.len();
                let text = match self.sel.ids.len() {
                    0 | 1 => format!("{total} {}", plural(total, "item", "items")),
                    n => format!("{n} of {total} selected"),
                };
                ui.add_space(6.0);
                ui.label(egui::RichText::new(text).color(p.weak));
                ui.add_space(14.0);
                self.faces_control(ui, p);
            }

            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.menu_button(egui::RichText::new("•••").color(p.weak), |ui| {
                    self.settings_menu(ui, p);
                });
                if let UpdateStatus::Available { version, .. } = &self.update_status {
                    let v = version.clone();
                    if ui
                        .button(egui::RichText::new(format!("Update {v}")).color(p.weak))
                        .clicked()
                    {
                        self.install_update();
                    }
                }
                if self.lib.dir.is_none() {
                    return;
                }
                ui.add_space(10.0);
                let mut filter_label = match self.filter {
                    RatingFilter::All => "All".to_string(),
                    RatingFilter::AtLeast(n) => format!("{n}+ stars"),
                    RatingFilter::Unrated => "Unrated".into(),
                    RatingFilter::Rejected => "Rejected".into(),
                };
                if let Some(people) = self.people.label() {
                    filter_label = if self.filter == RatingFilter::All {
                        people
                    } else {
                        format!("{filter_label} · {people}")
                    };
                }
                ui.menu_button(filter_label, |ui| {
                    let mut f = self.filter;
                    ui.radio_value(&mut f, RatingFilter::All, "All");
                    for n in 1..=5u8 {
                        ui.radio_value(&mut f, RatingFilter::AtLeast(n), format!("{n}+ stars"));
                    }
                    ui.radio_value(&mut f, RatingFilter::Unrated, "Unrated");
                    ui.radio_value(&mut f, RatingFilter::Rejected, "Rejected");
                    if faces::SUPPORTED {
                        ui.separator();
                        ui.label(egui::RichText::new("PEOPLE").small().color(p.weak));
                        let indexed = self.lib.items.iter().any(|i| i.faces.is_some());
                        // Toggles stay open so they can be combined.
                        ui.add_enabled_ui(indexed, |ui| {
                            tri_row(ui, "Smile", &mut self.people.smile, ["Yes", "No"], p);
                            tri_row(ui, "Eyes", &mut self.people.eyes, ["Open", "Closed"], p);
                        });
                        let hint = if indexed { "Yes and Open: everyone. No and Closed: anyone." } else { "Run Find faces first" };
                        ui.label(egui::RichText::new(hint).small().color(p.weak));
                    }
                    if f != self.filter {
                        self.filter = f;
                        ui.close_menu();
                    }
                });
                ui.menu_button("Sort", |ui| {
                    for (k, label) in [
                        (SortKey::Name, "Name"),
                        (SortKey::Date, "Capture date"),
                        (SortKey::Modified, "Modified"),
                        (SortKey::Size, "Size"),
                        (SortKey::Type, "Type"),
                        (SortKey::Reverse, "Reverse order"),
                    ] {
                        if k == SortKey::Reverse {
                            ui.separator();
                        }
                        if ui.button(label).clicked() {
                            self.cmds.push(Cmd::Sort(k));
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    ui.label(
                        egui::RichText::new("Sorting replaces the custom order.\nDrag to fine-tune, undo with ⌘Z.")
                            .small()
                            .color(p.weak),
                    );
                });
                ui.add_space(10.0);
                if self.config.view == ViewMode::Grid {
                    let r = ui
                        .scope(|ui| {
                            // The bar makes button backgrounds transparent; the rail needs a visible fill.
                            let sp = ui.spacing_mut();
                            sp.slider_width = 84.0;
                            sp.slider_rail_height = 4.0;
                            sp.interact_size.y = 14.0;
                            let v = ui.visuals_mut();
                            v.widgets.inactive.bg_fill = p.faint.gamma_multiply(0.55);
                            v.selection.bg_fill = p.weak;
                            ui.add(egui::Slider::new(&mut self.config.tile_size, 90.0..=520.0).show_value(false))
                        })
                        .inner;
                    if r.drag_stopped() {
                        let _ = self.config.save();
                    }
                    ui.add_space(10.0);
                }
            });
        });
    }

    fn settings_menu(&mut self, ui: &mut egui::Ui, p: Palette) {
        ui.set_min_width(220.0);
        ui.label(egui::RichText::new("Appearance").small().color(p.weak));
        let mut t = self.config.theme;
        ui.horizontal(|ui| {
            ui.radio_value(&mut t, AppTheme::System, "System");
            ui.radio_value(&mut t, AppTheme::Light, "Light");
            ui.radio_value(&mut t, AppTheme::Dark, "Dark");
        });
        let mut changed = t != self.config.theme;
        self.config.theme = t;
        changed |= ui.checkbox(&mut self.config.show_names, "Show file names").changed();
        changed |= ui
            .checkbox(&mut self.config.calculate_hashes, "Compute checksums")
            .on_hover_text("MD5, SHA-1 and SHA-256 in the metadata panel. Slower for large files.")
            .changed();
        if changed {
            let _ = self.config.save();
            self.meta_for = None;
        }
        ui.separator();
        let status = match &self.update_status {
            UpdateStatus::Checking => "Checking for updates".to_string(),
            UpdateStatus::Available { version, .. } => format!("Version {version} available"),
            UpdateStatus::UpToDate => "Up to date".into(),
            UpdateStatus::Downloading => "Installing update".into(),
            UpdateStatus::Applied => "Restart Tower to finish updating".into(),
            UpdateStatus::Failed(_) => "Update check failed".into(),
            UpdateStatus::Idle => String::new(),
        };
        ui.label(
            egui::RichText::new(format!("Tower {}  ·  {status}", env!("CARGO_PKG_VERSION")))
                .small()
                .color(p.weak),
        );
        ui.horizontal(|ui| {
            if ui.button("Check now").clicked() {
                self.update_status = UpdateStatus::Checking;
                spawn_update_check(self.update_tx.clone());
            }
            if matches!(self.update_status, UpdateStatus::Available { .. }) && ui.button("Install").clicked() {
                self.install_update();
            }
        });
        ui.separator();
        ui.label(
            egui::RichText::new(
                "⌘1 grid  ·  ⌘2 filmstrip  ·  Space toggle\n0–5 rate  ·  X reject  ·  A Affinity  ·  P PhotoCraft  ·  ⌘Z undo\n⌘[ ⌘] rotate  ·  ⇧⌘R rename  ·  ⌘E export\n⌘⌫ trash  ·  ⌘↑ enclosing folder",
            )
            .small()
            .color(p.weak),
        );
    }

    fn install_update(&mut self) {
        if let UpdateStatus::Available { download_url, .. } = &self.update_status {
            let url = download_url.clone();
            self.update_status = UpdateStatus::Downloading;
            spawn_self_update(url, self.update_tx.clone());
        }
    }

    // ----- empty state -------------------------------------------------------------

    fn empty_state(&mut self, ui: &mut egui::Ui, p: Palette) {
        let rect = ui.max_rect();
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_center_size(rect.center(), vec2(320.0, 420.0)))
                .layout(egui::Layout::top_down(Align::Center)),
        );
        child.add_space(40.0);
        if child
            .add(egui::Button::new(egui::RichText::new("Open Folder").size(14.0)).min_size(vec2(140.0, 32.0)))
            .clicked()
        {
            self.cmds.push(Cmd::OpenFolderDialog);
        }
        child.add_space(6.0);
        child.label(egui::RichText::new("or drop a folder here").color(p.weak));
        let recents: Vec<PathBuf> = self
            .config
            .recent_folders
            .iter()
            .filter(|d| d.is_dir())
            .take(5)
            .cloned()
            .collect();
        if !recents.is_empty() {
            child.add_space(30.0);
            child.label(egui::RichText::new("RECENT").small().color(p.weak));
            child.add_space(4.0);
            for r in recents {
                let parent = r.parent().map(|d| d.display().to_string()).unwrap_or_default();
                let home = dirs::home_dir().map(|h| h.display().to_string()).unwrap_or_default();
                let parent = if !home.is_empty() && parent.starts_with(&home) { parent.replacen(&home, "~", 1) } else { parent };
                let (rect, resp) = child.allocate_exact_size(vec2(320.0, 40.0), Sense::click());
                if resp.hovered() {
                    child.painter().rect_filled(rect, CornerRadius::same(8), p.panel);
                    child.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                let painter = child.painter();
                painter.text(rect.left_top() + vec2(12.0, 6.0), Align2::LEFT_TOP, file_name(&r), FontId::proportional(13.0), p.text);
                let sub = child.fonts(|f| {
                    let mut job = egui::text::LayoutJob::simple_singleline(parent.clone(), FontId::proportional(11.0), p.weak);
                    job.wrap = egui::text::TextWrapping { max_width: 296.0, max_rows: 1, break_anywhere: false, overflow_character: Some('…') };
                    f.layout_job(job)
                });
                child.painter().galley(rect.left_top() + vec2(12.0, 22.0), sub, p.weak);
                if resp.clicked() {
                    self.cmds.push(Cmd::OpenFolder(r));
                }
            }
        }
    }

    // ----- grid ------------------------------------------------------------------

    fn grid(&mut self, ui: &mut egui::Ui, p: Palette) {
        let n = self.view_ids.len();
        if n == 0 {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new(if self.lib.items.is_empty() {
                    "This folder is empty"
                } else {
                    "Nothing matches the filter"
                })
                .color(p.weak));
            });
            return;
        }
        // Cmd+scroll and pinch resize tiles, like the size slider.
        if ui.rect_contains_pointer(ui.max_rect()) {
            let z = ui.input(|i| i.zoom_delta());
            if (z - 1.0).abs() > 1e-4 {
                self.config.tile_size = (self.config.tile_size * z).clamp(90.0, 520.0);
            }
        }
        let width = ui.available_width();
        let geo = GridGeo::new(width, self.config.tile_size, self.config.show_names);
        self.grid_cols = geo.cols;
        let mut wanted = Vec::new();
        let scroll_focus = std::mem::take(&mut self.scroll_to_focus);

        egui::ScrollArea::vertical()
            .id_salt("grid")
            .drag_to_scroll(false)
            .auto_shrink(false)
            .show_viewport(ui, |ui, viewport| {
                let (rect, resp) = ui.allocate_exact_size(vec2(width, geo.height(n)), Sense::click_and_drag());
                let origin = rect.min.to_vec2();
                let to_local = |pt: Pos2| pt - origin;
                let painter = ui.painter_at(ui.clip_rect());

                if scroll_focus {
                    if let Some(i) = self.sel.focus.and_then(|f| self.view_ids.iter().position(|x| *x == f)) {
                        ui.scroll_to_rect(geo.cell(i).translate(origin).expand(geo.gap), None);
                    }
                }

                let pointer = ui.input(|i| i.pointer.interact_pos());
                let hover_idx = pointer
                    .filter(|_| resp.hovered())
                    .and_then(|pt| geo.hit(to_local(pt), n));

                // Visible rows only.
                let first_row = ((viewport.min.y - geo.pad) / geo.row_h).floor().max(0.0) as usize;
                let last_row = ((viewport.max.y - geo.pad) / geo.row_h).ceil().max(0.0) as usize;
                let start = (first_row * geo.cols).min(n);
                let end = ((last_row + 1) * geo.cols).min(n);
                let prefetch_end = (end + geo.cols * 2).min(n);

                let dragging_ids: HashSet<ItemId> = self
                    .reorder
                    .as_ref()
                    .filter(|r| r.target.is_some())
                    .map(|r| r.ids.iter().copied().collect())
                    .unwrap_or_default();

                for i in start..prefetch_end {
                    let id = self.view_ids[i];
                    let tex = self.touch(id, &mut wanted);
                    if i >= end {
                        continue;
                    }
                    let Some(item) = self.lib.get(id) else { continue };
                    let cell = geo.cell(i).translate(origin);
                    let bx = geo.img_box(i).translate(origin);
                    let selected = self.sel.ids.contains(&id);
                    if hover_idx == Some(i) && self.reorder.is_none() {
                        painter.rect_filled(cell.expand(7.0), CornerRadius::same(8), p.panel);
                    }
                    let dim = item.rejected || dragging_ids.contains(&id);
                    let img_rect = paint_thumb(&painter, bx, tex.as_ref(), item, p, dim);
                    if selected {
                        let w = if self.sel.focus == Some(id) && self.sel.ids.len() > 1 { 3.0_f32 } else { 2.0 };
                        painter.rect_stroke(img_rect.expand(3.0), CornerRadius::same(4), Stroke::new(w, p.strong), StrokeKind::Outside);
                    }
                    if self.config.show_names {
                        paint_caption(ui, &painter, item, Rect::from_min_max(pos2(cell.left(), bx.bottom() + 6.0), pos2(cell.right(), bx.bottom() + 22.0)), selected, p);
                    }
                }

                // --- interaction ---
                let mods = ui.input(|i| i.modifiers);
                if resp.drag_started() {
                    let press = ui.input(|i| i.pointer.press_origin()).unwrap_or_default();
                    match geo.hit(to_local(press), n) {
                        Some(i) => {
                            let id = self.view_ids[i];
                            if !self.sel.ids.contains(&id) {
                                self.click_select(id, mods);
                            }
                            let ids = self.selected_in_order();
                            self.reorder = Some(Reorder { ids, target: None });
                        }
                        None => {
                            let base = if mods.command || mods.shift { self.sel.ids.clone() } else { HashSet::new() };
                            self.marquee = Some(Marquee { start: to_local(press), base });
                        }
                    }
                }
                if resp.dragged() {
                    if let Some(pt) = pointer {
                        let local = to_local(pt);
                        if let Some(r) = &mut self.reorder {
                            r.target = Some(geo.insertion(local, n));
                        }
                        if let Some(m) = &self.marquee {
                            let band = Rect::from_two_pos(m.start, local);
                            let mut ids = m.base.clone();
                            for i in 0..n {
                                if geo.img_box(i).intersects(band) {
                                    ids.insert(self.view_ids[i]);
                                }
                            }
                            self.sel.focus = ids.iter().next().copied().filter(|_| self.sel.focus.is_none_or(|f| !ids.contains(&f))).or(self.sel.focus.filter(|f| ids.contains(f)));
                            self.sel.ids = ids;
                            let band_screen = band.translate(origin);
                            painter.rect_filled(band_screen, CornerRadius::same(2), p.strong.gamma_multiply(0.06));
                            painter.rect_stroke(band_screen, CornerRadius::same(2), Stroke::new(1.0_f32, p.weak), StrokeKind::Inside);
                        }
                        autoscroll(ui, pt, ui.clip_rect(), true);
                    }
                }
                if let Some(r) = &self.reorder {
                    if let Some(t) = r.target {
                        if let Some([a, b]) = geo.caret(t, n) {
                            painter.line_segment([a + origin, b + origin], Stroke::new(2.0_f32, p.strong));
                        }
                    }
                }
                if resp.drag_stopped() {
                    if let Some(r) = self.reorder.take() {
                        if let Some(t) = r.target {
                            self.finish_reorder(r.ids, t);
                        }
                    }
                    if let Some(m) = self.marquee.take() {
                        let _ = m;
                        if self.sel.focus.is_none() {
                            self.sel.focus = self.selected_in_order().first().copied();
                        }
                    }
                }
                if resp.clicked() {
                    match pointer.and_then(|pt| geo.hit(to_local(pt), n)) {
                        Some(i) => self.click_select(self.view_ids[i], mods),
                        None if !mods.command && !mods.shift => self.sel.clear(),
                        None => {}
                    }
                }
                if resp.double_clicked() {
                    if let Some(i) = pointer.and_then(|pt| geo.hit(to_local(pt), n)) {
                        self.sel.only(self.view_ids[i]);
                        self.cmds.push(Cmd::View(ViewMode::Film));
                    }
                }
                if resp.secondary_clicked() {
                    if let Some(i) = pointer.and_then(|pt| geo.hit(to_local(pt), n)) {
                        let id = self.view_ids[i];
                        if !self.sel.ids.contains(&id) {
                            self.sel.only(id);
                        }
                    }
                }
                resp.context_menu(|ui| self.context_menu(ui));
                if self.reorder.is_some() {
                    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                }
            });

        if !wanted.is_empty() {
            self.loader.request_thumbs(wanted);
        }
    }

    fn finish_reorder(&mut self, ids: Vec<ItemId>, target: usize) {
        let before_order = self.lib.order();
        let before = self.view_ids.get(target).copied();
        // Dropping after the last visible item: place right after it in the full list.
        let before = before.or_else(|| {
            let last = *self.view_ids.last()?;
            let idx = self.lib.index_of(last)?;
            self.lib.items.get(idx + 1).map(|i| i.id)
        });
        self.lib.move_ids(&ids, before);
        if self.lib.order() != before_order {
            self.undo.push(Undo::Order(before_order));
            self.notify_undo(format!("Moved {} {}", ids.len(), plural(ids.len(), "item", "items")));
        }
    }

    fn context_menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(180.0);
        let n = self.targets().len();
        if n == 0 {
            if ui.button("Select all").clicked() {
                self.cmds.push(Cmd::SelectAll);
                ui.close_menu();
            }
            return;
        }
        let mut item = |ui: &mut egui::Ui, label: &str, cmd: Cmd| {
            if ui.button(label).clicked() {
                self.cmds.push(cmd);
                ui.close_menu();
            }
        };
        if self.config.view == ViewMode::Grid {
            item(ui, "View in filmstrip", Cmd::View(ViewMode::Film));
        }
        item(ui, "Open in Affinity  (A)", Cmd::OpenWith("Affinity"));
        item(ui, "Open in PhotoCraft  (P)", Cmd::OpenWith("PhotoCraft"));
        item(ui, "Open with default app", Cmd::OpenExternal);
        item(ui, reveal_label(), Cmd::Reveal);
        ui.separator();
        item(ui, if n > 1 { "Rename…" } else { "Rename" }, Cmd::Rename);
        item(ui, "Rotate left", Cmd::Rotate(false));
        item(ui, "Rotate right", Cmd::Rotate(true));
        item(ui, "Shift capture time…", Cmd::Time);
        item(ui, "Export…", Cmd::Export);
        if n > 1 {
            item(ui, "Contact sheet…", Cmd::Sheet);
        }
        ui.separator();
        item(ui, "Move to Trash", Cmd::Trash);
    }

    // ----- filmstrip ----------------------------------------------------------------

    fn filmstrip(&mut self, ui: &mut egui::Ui, p: Palette) {
        let full = ui.available_rect_before_wrap();
        let strip_h = 104.0;
        let viewer = Rect::from_min_max(full.min, pos2(full.max.x, full.max.y - strip_h));
        let strip = Rect::from_min_max(pos2(full.min.x, full.max.y - strip_h), full.max);
        self.viewer(ui, viewer, p);
        let mut strip_ui = ui.new_child(egui::UiBuilder::new().max_rect(strip));
        self.strip(&mut strip_ui, p);
        ui.allocate_rect(full, Sense::hover());
    }

    fn viewer(&mut self, ui: &mut egui::Ui, rect: Rect, p: Palette) {
        let had_loupe = self.loupe.take().is_some();
        let multi = self.compare_ids();
        if multi.len() > 1 {
            self.compare(ui, rect, multi, p);
            return;
        }
        let resp = ui.allocate_rect(rect, Sense::click_and_drag());
        let Some(id) = self.sel.focus.filter(|f| self.view_ids.contains(f)) else {
            ui.painter().text(rect.center(), Align2::CENTER_CENTER, "No image selected", FontId::proportional(13.0), p.weak);
            return;
        };
        if self.film.id != Some(id) {
            self.film = FilmState {
                id: Some(id),
                ..Default::default()
            };
        }
        let Some(item) = self.lib.get(id).cloned() else { return };
        let ppp = ui.ctx().pixels_per_point();

        if !item.kind.is_visual() {
            let painter = ui.painter_at(rect);
            painter.text(rect.center(), Align2::CENTER_CENTER, item.ext.to_uppercase(), FontId::proportional(40.0), p.faint);
            painter.text(rect.center() + vec2(0.0, 36.0), Align2::CENTER_CENTER, &item.name, FontId::proportional(13.0), p.weak);
            if resp.double_clicked() {
                self.cmds.push(Cmd::OpenExternal);
            }
            return;
        }

        let full_tex = self.fulls.get(&id).cloned();
        let thumb_tex = self.slots.get(&id).and_then(|s| s.tex.clone());

        // Faces toggle and strip: the image gives up the top band while it is on.
        let indexed = faces::SUPPORTED && self.lib.items.iter().any(|i| i.faces.is_some());
        let outer = rect;
        let mut rect = rect;
        let mut zoom_to: Option<Pos2> = None;
        if indexed {
            let label = egui::RichText::new("Faces").size(12.0).color(if self.config.show_faces { p.strong } else { p.weak });
            let btn = egui::Button::new(label)
                .corner_radius(CornerRadius::same(11))
                .min_size(vec2(0.0, 22.0))
                .fill(if self.config.show_faces { p.hover } else { Color32::TRANSPARENT });
            let size = vec2(58.0, 22.0);
            let r = Rect::from_min_size(pos2(rect.right() - 16.0 - size.x, rect.top() + 12.0), size);
            if ui.put(r, btn).on_hover_text("Show every face up close").clicked() {
                self.config.show_faces = !self.config.show_faces;
            }
        }
        if indexed && self.config.show_faces {
            let band = Rect::from_min_size(rect.min + vec2(0.0, 8.0), vec2(rect.width(), 92.0));
            rect.min.y = band.bottom();
            let tex = full_tex.clone().or(thumb_tex.clone());
            zoom_to = self.face_strip(ui, band, item.faces.as_ref(), tex.as_ref(), p);
        }
        let painter = ui.painter_at(rect);
        let strip = rect.top() > outer.top();
        let area = Rect::from_min_max(rect.min + vec2(32.0, if strip { 6.0 } else { 24.0 }), rect.max - vec2(32.0, if strip { 32.0 } else { 24.0 + 22.0 }));
        // Under the face strip the image hugs the strip instead of centering in the leftover space.
        let mid = if strip { pos2(rect.center().x, area.center().y) } else { rect.center() };

        let Some(tex) = full_tex.clone().or(thumb_tex) else {
            let msg = self.full_errors.get(&id).cloned().unwrap_or_default();
            painter.text(rect.center(), Align2::CENTER_CENTER, if msg.is_empty() { "Loading" } else { "Can't display this file" }, FontId::proportional(13.0), p.weak);
            return;
        };
        // Natural size in texels: the full texture when available, otherwise the thumbnail
        // scaled to the image's aspect at an assumed full resolution.
        let tsize = tex.size_vec2();
        let natural = if full_tex.is_some() {
            tsize
        } else {
            let long = item
                .info
                .as_ref()
                .map(|i| i.width.max(i.height) as f32)
                .filter(|l| *l > 0.0)
                .unwrap_or(tsize.max_elem());
            tsize * (long / tsize.max_elem())
        };
        let fit = (area.width() / natural.x).min(area.height() / natural.y).min(1.0 / ppp * 2.0).max(0.01);
        ui.ctx().data_mut(|d| d.insert_temp(Id::new("film_fit"), fit));
        let max_scale = 8.0 / ppp;

        // Clicked a face in the strip: 100% centered on it.
        if let (Some(uv), Some(_)) = (zoom_to, &full_tex) {
            let new = (1.0 / ppp).max(fit * 2.0).min(max_scale);
            self.film.scale = Some(new);
            self.film.offset = -(uv.to_vec2() - vec2(0.5, 0.5)) * natural * new;
        }

        // Zoom around the pointer.
        if resp.hovered() {
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
            let factor = pinch * (scroll.y * 0.0025).exp();
            if (factor - 1.0).abs() > 1e-4 && full_tex.is_some() {
                let cur = self.film.scale.unwrap_or(fit);
                let new = (cur * factor).clamp(fit.min(0.05), max_scale);
                if let Some(ptr) = ui.input(|i| i.pointer.hover_pos()) {
                    let center = mid + self.film.offset;
                    let rel = ptr - center;
                    let k = new / cur;
                    self.film.offset = ptr - mid - rel * k;
                }
                if new <= fit * 1.001 {
                    self.film.scale = None;
                    self.film.offset = Vec2::ZERO;
                } else {
                    self.film.scale = Some(new);
                }
            }
        }
        if resp.double_clicked() && full_tex.is_some() {
            if self.film.scale.is_some() {
                self.film.scale = None;
                self.film.offset = Vec2::ZERO;
            } else {
                let new = (1.0 / ppp).max(fit * 2.0).min(max_scale);
                if let Some(ptr) = resp.interact_pointer_pos() {
                    let rel = ptr - mid;
                    self.film.offset = rel - rel * (new / fit);
                }
                self.film.scale = Some(new);
            }
        }
        if resp.dragged() && self.film.scale.is_some() {
            self.film.offset += resp.drag_delta();
        }
        let scale = self.film.scale.unwrap_or(fit);
        let size = natural * scale;
        // Keep the image from leaving the viewer.
        let slack = ((size - rect.size()) / 2.0).max(Vec2::ZERO);
        self.film.offset = self.film.offset.clamp(-slack, slack);
        let img_rect = Rect::from_center_size(mid + self.film.offset, size);
        let tint = if item.rejected { Color32::from_white_alpha(110) } else { Color32::WHITE };
        painter.image(tex.id(), img_rect, UV, tint);

        // Feed the sidebar loupe: twice the current zoom, at least 1:1 pixels.
        if let (Some(pt), Some(full)) = (resp.hover_pos().filter(|pt| img_rect.contains(*pt)), &full_tex) {
            if !resp.dragged() {
                self.loupe = Some(Loupe {
                    id,
                    tex: full.clone(),
                    uv: ((pt - img_rect.min) / img_rect.size()).to_pos2(),
                    mag: (scale * ppp * 2.0).max(1.0),
                });
            }
        }
        if had_loupe || self.loupe.is_some() {
            // The sidebar is drawn before this panel; catch up next frame.
            ui.ctx().request_repaint();
        }

        self.star_widget(ui, id, pos2(rect.center().x, rect.bottom() - 16.0), item.rating, 6.0, 17.0, p);

        if self.film.scale.is_some() {
            ui.ctx().set_cursor_icon(if resp.dragged() { CursorIcon::Grabbing } else { CursorIcon::Grab });
        }
        // Zoom readout.
        let pct = if full_tex.is_some() { scale * ppp * 100.0 } else { 0.0 };
        let mut readout = if self.film.scale.is_none() { "Fit".to_string() } else { format!("{pct:.0}%") };
        if item.kind == Kind::Raw {
            readout.push_str("  ·  embedded preview");
        }
        let galley = painter.layout_no_wrap(readout, FontId::proportional(11.0), p.text);
        let pill = Rect::from_min_size(
            rect.right_bottom() - vec2(16.0 + galley.size().x + 16.0, 12.0 + galley.size().y + 8.0),
            galley.size() + vec2(16.0, 8.0),
        );
        painter.rect_filled(pill, CornerRadius::same(10), p.canvas.gamma_multiply(0.85));
        painter.galley(pill.min + vec2(8.0, 4.0), galley, p.text);
    }

    /// Row of square face crops. Returns the face center (UV) when one is clicked.
    fn face_strip(&mut self, ui: &mut egui::Ui, band: Rect, faces: Option<&Faces>, tex: Option<&TextureHandle>, p: Palette) -> Option<Pos2> {
        let painter = ui.painter_at(band);
        let (Some(f), Some(tex)) = (faces.filter(|f| f.count() > 0), tex) else {
            let msg = if faces.is_none() { "Not indexed yet" } else { "No faces" };
            painter.text(band.center(), Align2::CENTER_CENTER, msg, FontId::proportional(12.0), p.weak);
            return None;
        };
        let gap = 10.0;
        let n = f.count();
        let side = ((band.width() - 160.0 - gap * (n as f32 - 1.0)) / n as f32).clamp(36.0, band.height());
        let fit_n = (((band.width() - 160.0) + gap) / (side + gap)).floor().max(1.0) as usize;
        let shown = n.min(fit_n);
        let row_w = shown as f32 * side + (shown as f32 - 1.0) * gap;
        let tsize = tex.size_vec2();
        let mut clicked = None;
        for (k, face) in f.faces.iter().take(shown).enumerate() {
            let cell = Rect::from_min_size(
                pos2(band.center().x - row_w / 2.0 + k as f32 * (side + gap), band.center().y - side / 2.0),
                vec2(side, side),
            );
            // Square crop around the face with some margin, in texture pixels.
            let center = pos2((face.x + face.w / 2.0) * tsize.x, (face.y + face.h / 2.0) * tsize.y);
            let half = (face.w * tsize.x).max(face.h * tsize.y) * 0.8;
            let min = (center - vec2(half, half)).max(Pos2::ZERO);
            let max = (center + vec2(half, half)).min(tsize.to_pos2());
            let uv = Rect::from_min_max((min.to_vec2() / tsize).to_pos2(), (max.to_vec2() / tsize).to_pos2());
            let dst = fit_rect(cell, max - min);
            painter.rect_filled(cell, CornerRadius::same(6), p.tile);
            painter.image(tex.id(), dst, uv, Color32::WHITE);
            let resp = ui.interact(cell, Id::new(("face", k)), Sense::click());
            if resp.hovered() {
                painter.rect_stroke(dst, CornerRadius::ZERO, Stroke::new(1.5_f32, p.strong), StrokeKind::Outside);
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let tip = match (face.smile, face.eyes_closed) {
                (true, false) => "Smiling",
                (true, true) => "Smiling, eyes closed",
                (false, true) => "Eyes closed",
                (false, false) => "Not smiling",
            };
            if resp.on_hover_text(format!("{tip}  ·  click to zoom")).clicked() {
                clicked = Some(pos2(center.x / tsize.x, center.y / tsize.y));
            }
        }
        if shown < n {
            painter.text(
                pos2(band.center().x + row_w / 2.0 + 12.0, band.center().y),
                Align2::LEFT_CENTER,
                format!("+{}", n - shown),
                FontId::proportional(12.0),
                p.weak,
            );
        }
        clicked
    }

    /// Clickable 5-star row. Clicking the current rating clears it.
    fn star_widget(&mut self, ui: &mut egui::Ui, id: ItemId, center: Pos2, rating: u8, r: f32, step: f32, p: Palette) {
        let rect = Rect::from_center_size(center, vec2(step * 5.0 + 6.0, step + 6.0));
        let resp = ui.interact(rect, Id::new(("stars", id)), Sense::click());
        let hover = resp.hover_pos().and_then(|pt| star_hit(center, step, pt));
        paint_rating(ui.painter(), center, hover.unwrap_or(rating), r, step, if hover.is_some() { p.text } else { p.weak }, p.faint);
        if hover.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            if let Some(n) = resp.interact_pointer_pos().and_then(|pt| star_hit(center, step, pt)) {
                self.cmds.push(Cmd::RateItem(id, if n == rating { 0 } else { n }));
            }
        }
    }

    /// Several selected images side by side, each with its own rating.
    fn compare(&mut self, ui: &mut egui::Ui, rect: Rect, mut ids: Vec<ItemId>, p: Palette) {
        ui.allocate_rect(rect, Sense::hover());
        let total = ids.len();
        const MAX: usize = 12;
        ids.truncate(MAX);
        let n = ids.len();
        let gap = 16.0;
        let cap = 44.0;
        let area = rect.shrink2(vec2(28.0, 18.0));
        let aspects: Vec<f32> = ids
            .iter()
            .map(|id| {
                self.lib
                    .get(*id)
                    .and_then(|i| i.info.as_ref())
                    .filter(|i| i.width > 0 && i.height > 0)
                    .map(|i| i.width as f32 / i.height as f32)
                    .unwrap_or(1.5)
            })
            .collect();
        // Pick the column count that gives the images the most room.
        let mut best = (1usize, -1.0f32);
        for cols in 1..=n {
            let rows = n.div_ceil(cols);
            let cw = (area.width() - (cols as f32 - 1.0) * gap) / cols as f32;
            let ch = (area.height() - (rows as f32 - 1.0) * gap) / rows as f32 - cap;
            if cw <= 20.0 || ch <= 20.0 {
                continue;
            }
            let score: f32 = aspects.iter().map(|a| { let w = cw.min(ch * a); w * (w / a) }).sum();
            if score > best.1 {
                best = (cols, score);
            }
        }
        let cols = best.0;
        let rows = n.div_ceil(cols);
        let cw = ((area.width() - (cols as f32 - 1.0) * gap) / cols as f32).max(20.0);
        let ch = ((area.height() - (rows as f32 - 1.0) * gap) / rows as f32).max(20.0 + cap);
        let painter = ui.painter_at(rect);
        let mut wanted = Vec::new();
        for (k, id) in ids.iter().enumerate() {
            let (row, col) = (k / cols, k % cols);
            // Center a short last row.
            let in_row = if row == rows - 1 { n - row * cols } else { cols };
            let row_w = in_row as f32 * cw + (in_row as f32 - 1.0) * gap;
            let x0 = area.center().x - row_w / 2.0 + col as f32 * (cw + gap);
            let y0 = area.top() + (area.height() - (rows as f32 * ch + (rows as f32 - 1.0) * gap)) / 2.0 + row as f32 * (ch + gap);
            let cell = Rect::from_min_size(pos2(x0, y0), vec2(cw, ch));
            let thumb = self.touch(*id, &mut wanted);
            let tex = self.fulls.get(id).cloned().or(thumb);
            let Some(item) = self.lib.get(*id).cloned() else { continue };
            // Image, name and stars form one block, centered in the cell.
            let fit = fit_rect(Rect::from_min_size(cell.min, vec2(cw, ch - cap)), vec2(aspects[k], 1.0));
            let top = cell.top() + (ch - fit.height() - cap) / 2.0;
            let img_box = Rect::from_min_size(pos2(cell.center().x - fit.width() / 2.0, top), fit.size());
            let img = paint_thumb(&painter, img_box, tex.as_ref(), &item, p, item.rejected);
            if self.sel.focus == Some(*id) {
                painter.rect_stroke(img.expand(3.0), CornerRadius::same(3), Stroke::new(2.0_f32, p.strong), StrokeKind::Outside);
            }
            let name = ui.fonts(|f| {
                let mut job = egui::text::LayoutJob::simple_singleline(item.name.clone(), FontId::proportional(11.5), p.weak);
                job.wrap = egui::text::TextWrapping { max_width: cw, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
                f.layout_job(job)
            });
            painter.galley(pos2(cell.center().x - name.size().x / 2.0, img_box.bottom() + 8.0), name, p.weak);
            let resp = ui.interact(img_box, Id::new(("cmp", *id)), Sense::click());
            if resp.double_clicked() {
                self.sel.only(*id);
            } else if resp.clicked() && ui.input(|i| i.modifiers.command) {
                // Cmd+click drops the image from the selection.
                self.sel.ids.remove(id);
                if self.sel.focus == Some(*id) {
                    self.sel.focus = ids.iter().copied().find(|o| o != id && self.sel.ids.contains(o));
                }
                if self.sel.anchor == Some(*id) {
                    self.sel.anchor = self.sel.focus;
                }
            } else if resp.clicked() {
                self.sel.focus = Some(*id);
            }
            self.star_widget(ui, *id, pos2(cell.center().x, img_box.bottom() + 32.0), item.rating, 6.0, 17.0, p);
        }
        if total > n {
            painter.text(rect.right_bottom() + vec2(-16.0, -10.0), Align2::RIGHT_BOTTOM, format!("Showing {n} of {total}"), FontId::proportional(11.0), p.weak);
        }
        if !wanted.is_empty() {
            self.loader.request_thumbs(wanted);
        }
    }

    fn strip(&mut self, ui: &mut egui::Ui, p: Palette) {
        let n = self.view_ids.len();
        if n == 0 {
            return;
        }
        let rect = ui.max_rect();
        let pad = 20.0;
        let gap = 10.0;
        let box_h = rect.height() - 40.0;
        let box_w = (box_h * 1.5).round();
        let step = box_w + gap;
        let content_w = 2.0 * pad + n as f32 * step - gap;
        let y0 = rect.top() + 8.0;

        // Vertical wheel scrolls the strip sideways.
        if ui.rect_contains_pointer(rect) {
            ui.ctx().input_mut(|i| {
                if i.smooth_scroll_delta.x.abs() < i.smooth_scroll_delta.y.abs() {
                    i.smooth_scroll_delta = vec2(i.smooth_scroll_delta.y, 0.0);
                }
            });
        }

        let scroll_focus = self.scroll_to_focus || self.film.id != self.sel.focus;
        self.scroll_to_focus = false;
        let mut wanted = Vec::new();
        egui::ScrollArea::horizontal()
            .id_salt("strip")
            .drag_to_scroll(false)
            .auto_shrink(false)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show_viewport(ui, |ui, viewport| {
                let (crect, resp) = ui.allocate_exact_size(vec2(content_w.max(rect.width()), rect.height()), Sense::click_and_drag());
                let ox = crect.min.x;
                let painter = ui.painter_at(ui.clip_rect());
                let bx = |i: usize| Rect::from_min_size(pos2(ox + pad + i as f32 * step, y0), vec2(box_w, box_h));
                let hit = |x: f32| -> Option<usize> {
                    let f = (x - ox - pad) / step;
                    if f < 0.0 {
                        return None;
                    }
                    let i = f.floor() as usize;
                    (i < n && (x - ox - pad - i as f32 * step) <= box_w).then_some(i)
                };
                if scroll_focus {
                    if let Some(i) = self.sel.focus.and_then(|f| self.view_ids.iter().position(|x| *x == f)) {
                        ui.scroll_to_rect(bx(i), Some(Align::Center));
                    }
                }
                let first = (((viewport.min.x - pad) / step).floor().max(0.0) as usize).min(n);
                let last = (((viewport.max.x - pad) / step).ceil().max(0.0) as usize + 4).min(n);
                let ptr = ui.input(|i| i.pointer.hover_pos());
                for i in first..last {
                    let id = self.view_ids[i];
                    let tex = self.touch(id, &mut wanted);
                    let Some(item) = self.lib.get(id) else { continue };
                    let r = bx(i);
                    let dragging = self.reorder.as_ref().is_some_and(|d| d.target.is_some() && d.ids.contains(&id));
                    let img = paint_thumb(&painter, r, tex.as_ref(), item, p, item.rejected || dragging);
                    if self.sel.ids.contains(&id) {
                        painter.rect_stroke(img.expand(2.0), CornerRadius::same(3), Stroke::new(if self.sel.focus == Some(id) { 2.5_f32 } else { 1.5 }, p.strong), StrokeKind::Outside);
                    }
                    let sc = pos2(r.center().x, r.bottom() + 12.0);
                    let hover = ptr.and_then(|pt| star_hit(sc, 9.5, pt));
                    paint_rating(&painter, sc, hover.unwrap_or(item.rating), 3.4, 9.5, if hover.is_some() { p.text } else { p.weak }, p.faint.gamma_multiply(0.7));
                    if hover.is_some() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                }

                let pointer = ui.input(|i| i.pointer.interact_pos());
                let mods = ui.input(|i| i.modifiers);
                let star_at = |pt: Pos2| -> Option<(usize, u8)> {
                    let i = hit(pt.x)?;
                    let r = bx(i);
                    star_hit(pos2(r.center().x, r.bottom() + 12.0), 9.5, pt).map(|n| (i, n))
                };
                if resp.drag_started() {
                    if let Some(i) = ui
                        .input(|i| i.pointer.press_origin())
                        .filter(|pt| star_at(*pt).is_none())
                        .and_then(|pt| hit(pt.x))
                    {
                        let id = self.view_ids[i];
                        if !self.sel.ids.contains(&id) {
                            self.click_select(id, mods);
                        }
                        self.reorder = Some(Reorder { ids: self.selected_in_order(), target: None });
                    }
                }
                if resp.dragged() {
                    if let (Some(pt), Some(r)) = (pointer, self.reorder.as_mut()) {
                        let f = ((pt.x - ox - pad + gap / 2.0) / step).round().max(0.0) as usize;
                        r.target = Some(f.min(n));
                        autoscroll(ui, pt, ui.clip_rect(), false);
                    }
                }
                if let Some(t) = self.reorder.as_ref().and_then(|r| r.target) {
                    let x = if t < n { bx(t).left() - gap / 2.0 } else { bx(n - 1).right() + gap / 2.0 };
                    painter.line_segment([pos2(x, y0 - 4.0), pos2(x, y0 + box_h + 4.0)], Stroke::new(2.0_f32, p.strong));
                }
                if resp.drag_stopped() {
                    if let Some(r) = self.reorder.take() {
                        if let Some(t) = r.target {
                            self.finish_reorder(r.ids, t);
                        }
                    }
                }
                if resp.clicked() {
                    if let Some((i, n)) = pointer.and_then(star_at) {
                        let id = self.view_ids[i];
                        let cur = self.lib.get(id).map(|it| it.rating).unwrap_or(0);
                        self.cmds.push(Cmd::RateItem(id, if n == cur { 0 } else { n }));
                    } else if let Some(i) = pointer.and_then(|pt| hit(pt.x)) {
                        self.click_select(self.view_ids[i], mods);
                    }
                }
                if resp.secondary_clicked() {
                    if let Some(i) = pointer.and_then(|pt| hit(pt.x)) {
                        let id = self.view_ids[i];
                        if !self.sel.ids.contains(&id) {
                            self.sel.only(id);
                        }
                    }
                }
                resp.context_menu(|ui| self.context_menu(ui));
            });
        if !wanted.is_empty() {
            self.loader.request_thumbs(wanted);
        }
    }

    // ----- sidebar ---------------------------------------------------------------

    fn sidebar(&mut self, ui: &mut egui::Ui, p: Palette) {
        egui::ScrollArea::vertical()
            .id_salt("side")
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.add_space(4.0);
                let n = self.sel.ids.len();
                if n > 1 {
                    self.side_multi(ui, p);
                } else if let Some(id) = self.sel.focus.filter(|f| self.lib.get(*f).is_some()) {
                    self.side_single(ui, id, p);
                } else {
                    self.side_folder(ui, p);
                }
                ui.add_space(24.0);
            });
    }

    fn side_folder(&mut self, ui: &mut egui::Ui, p: Palette) {
        ui.label(egui::RichText::new(self.folder_name()).heading());
        let items = &self.lib.items;
        let size: u64 = items.iter().map(|i| i.size).sum();
        ui.label(egui::RichText::new(format!("{} {}  ·  {}", items.len(), plural(items.len(), "file", "files"), human_size(size))).color(p.weak));
        ui.add_space(14.0);
        let ids: Vec<ItemId> = items.iter().map(|i| i.id).collect();
        self.common_rows(ui, &ids, p);
        ui.add_space(14.0);
        if !self.view_ids.is_empty() {
            ui.horizontal_wrapped(|ui| {
                if pill(ui, "Contact sheet…").clicked() {
                    self.cmds.push(Cmd::Sheet);
                }
            });
        }
        if let Some(dir) = &self.lib.dir {
            ui.add_space(14.0);
            ui.label(egui::RichText::new(dir.display().to_string()).small().color(p.weak));
        }
    }

    fn side_single(&mut self, ui: &mut egui::Ui, id: ItemId, p: Palette) {
        let Some(item) = self.lib.get(id).cloned() else { return };
        let w = ui.available_width();

        if self.config.view == ViewMode::Grid && item.kind.is_visual() {
            let tex = self.slots.get(&id).and_then(|s| s.tex.clone());
            let max_h = 240.0;
            let size = match &tex {
                Some(t) => {
                    let s = t.size_vec2();
                    let k = (w / s.x).min(max_h / s.y);
                    s * k
                }
                None => vec2(w, w * 0.66),
            };
            let (r, resp) = ui.allocate_exact_size(vec2(w, size.y), Sense::click());
            let img = Rect::from_min_size(r.min, size);
            match tex {
                Some(t) => {
                    ui.painter().image(t.id(), img, UV, Color32::WHITE);
                }
                None => {
                    ui.painter().rect_filled(img, CornerRadius::same(3), p.tile);
                }
            }
            if resp.double_clicked() {
                self.cmds.push(Cmd::View(ViewMode::Film));
            }
            ui.add_space(14.0);
        } else if self.config.view == ViewMode::Film && item.kind.is_visual() {
            self.loupe_box(ui, &item, w, p);
            ui.add_space(14.0);
        }

        // Name, click to rename.
        let editing = self.inline_rename.as_ref().is_some_and(|(i, _)| *i == id);
        if editing {
            let mut commit = None;
            if let Some((_, text)) = &mut self.inline_rename {
                let r = ui.add(egui::TextEdit::singleline(text).font(egui::TextStyle::Heading).desired_width(w));
                r.request_focus();
                if ui.input(|i| i.key_pressed(Key::Enter)) {
                    commit = Some(Some(text.to_string()));
                } else if ui.input(|i| i.key_pressed(Key::Escape)) || r.lost_focus() {
                    commit = Some(None);
                }
            }
            if let Some(c) = commit {
                self.inline_rename = None;
                if let Some(name) = c {
                    self.cmds.push(Cmd::InlineRename(id, name));
                }
            }
        } else {
            let r = ui.add(egui::Label::new(egui::RichText::new(&item.name).heading()).wrap().sense(Sense::click()));
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::Text);
            }
            if r.on_hover_text("Click to rename").clicked() {
                self.inline_rename = Some((id, item.name.clone()));
            }
        }

        let mut sub = vec![item.ext.to_uppercase(), human_size(item.size)];
        if let Some(info) = &item.info {
            if info.width > 0 {
                sub.push(format!("{} × {}", info.width, info.height));
            }
        }
        ui.label(egui::RichText::new(sub.join("  ·  ")).color(p.weak));
        ui.add_space(10.0);

        if item.kind.is_visual() {
            self.rating_row(ui, item.rating, item.rejected, p);
            ui.add_space(10.0);
            if let Some(info) = &item.info {
                fact_lines(ui, info, p);
            }
            if let Some(f) = &item.faces {
                ui.label(egui::RichText::new(f.summary()).color(p.weak));
            }
            ui.add_space(12.0);
        }

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            if item.kind.is_visual() {
                if pill(ui, "Rotate left").clicked() {
                    self.cmds.push(Cmd::Rotate(false));
                }
                if pill(ui, "Rotate right").clicked() {
                    self.cmds.push(Cmd::Rotate(true));
                }
                if pill(ui, "Shift time…").clicked() {
                    self.cmds.push(Cmd::Time);
                }
                if pill(ui, "Export…").clicked() {
                    self.cmds.push(Cmd::Export);
                }
            }
            if pill(ui, reveal_label()).clicked() {
                self.cmds.push(Cmd::Reveal);
            }
            if pill(ui, "Trash").clicked() {
                self.cmds.push(Cmd::Trash);
            }
        });
        if let Some(err) = self.full_errors.get(&id) {
            ui.add_space(8.0);
            ui.label(egui::RichText::new(err).small().color(p.danger));
        }

        ui.add_space(22.0);
        self.metadata_sections(ui, p);
    }

    /// Fixed-size box above the name in filmstrip view: the whole image, or a magnified
    /// crop around the pointer while it hovers the main image.
    fn loupe_box(&mut self, ui: &mut egui::Ui, item: &Item, w: f32, p: Palette) {
        let h = (w * 0.75).min(260.0);
        let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
        let painter = ui.painter_at(r);
        painter.rect_filled(r, CornerRadius::same(6), p.tile);
        if let Some(l) = self.loupe.as_ref().filter(|l| l.id == item.id) {
            let ppp = ui.ctx().pixels_per_point();
            let tsize = l.tex.size_vec2();
            let span = r.size() * ppp / l.mag / tsize;
            let mut min = l.uv - span / 2.0;
            for (m, s) in [(&mut min.x, span.x), (&mut min.y, span.y)] {
                *m = if s >= 1.0 { (1.0 - s) / 2.0 } else { m.clamp(0.0, 1.0 - s) };
            }
            let uv = Rect::from_min_size(min, span);
            // Letterbox when the crop is larger than the image.
            let mut dst = r;
            if span.x > 1.0 {
                dst = Rect::from_center_size(r.center(), vec2(r.width() / span.x, dst.height()));
            }
            if span.y > 1.0 {
                dst = Rect::from_center_size(r.center(), vec2(dst.width(), r.height() / span.y));
            }
            let uv = Rect::from_min_max(uv.min.max(Pos2::ZERO), uv.max.min(pos2(1.0, 1.0)));
            painter.image(l.tex.id(), dst, uv, Color32::WHITE);
            let label = painter.layout_no_wrap(format!("{:.0}%", l.mag * 100.0), FontId::proportional(10.5), p.text);
            let pill = Rect::from_min_size(r.right_bottom() - label.size() - vec2(18.0, 14.0), label.size() + vec2(10.0, 6.0));
            painter.rect_filled(pill, CornerRadius::same(8), p.canvas.gamma_multiply(0.85));
            painter.galley(pill.min + vec2(5.0, 3.0), label, p.text);
        } else if let Some(t) = self.slots.get(&item.id).and_then(|s| s.tex.clone()) {
            let img = fit_rect(r, t.size_vec2());
            painter.image(t.id(), img, UV, Color32::WHITE);
        }
    }

    fn metadata_sections(&mut self, ui: &mut egui::Ui, p: Palette) {
        let Some(report) = self.meta.clone() else {
            ui.label(egui::RichText::new("Reading metadata").small().color(p.weak));
            return;
        };
        ui.add(
            egui::TextEdit::singleline(&mut self.meta_filter)
                .hint_text("Filter metadata")
                .font(egui::TextStyle::Small)
                .desired_width(f32::INFINITY),
        );
        ui.add_space(8.0);
        let q = self.meta_filter.to_lowercase();
        for sec in &report.sections {
            let rows: Vec<_> = sec
                .entries
                .iter()
                .filter(|e| q.is_empty() || e.key.to_lowercase().contains(&q) || e.value.to_lowercase().contains(&q))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let open = !sec.name.starts_with("Hashes");
            egui::CollapsingHeader::new(egui::RichText::new(sec.name.to_uppercase()).small().color(p.weak))
                .id_salt(&sec.name)
                .default_open(open)
                .show_unindented(ui, |ui| {
                    for e in rows {
                        if kv_row(ui, &e.key, &e.value, p).clicked() {
                            self.cmds.push(Cmd::Copy(e.value.clone()));
                        }
                    }
                    ui.add_space(6.0);
                });
        }
    }

    fn side_multi(&mut self, ui: &mut egui::Ui, p: Palette) {
        let ids = self.selected_in_order();
        let items: Vec<&Item> = ids.iter().filter_map(|id| self.lib.get(*id)).collect();
        let n = items.len();
        ui.label(egui::RichText::new(format!("{n} selected")).heading());
        let size: u64 = items.iter().map(|i| i.size).sum();
        let mut types: Vec<(String, usize)> = Vec::new();
        for it in &items {
            let e = it.ext.to_uppercase();
            match types.iter_mut().find(|(t, _)| *t == e) {
                Some((_, c)) => *c += 1,
                None => types.push((e, 1)),
            }
        }
        types.sort_by(|a, b| b.1.cmp(&a.1));
        let types_txt = types
            .iter()
            .take(4)
            .map(|(t, c)| format!("{c} {t}"))
            .collect::<Vec<_>>()
            .join(", ");
        ui.label(egui::RichText::new(format!("{types_txt}  ·  {}", human_size(size))).color(p.weak));
        ui.add_space(12.0);

        let any_visual = items.iter().any(|i| i.kind.is_visual());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            if pill(ui, "Rename…").clicked() {
                self.cmds.push(Cmd::Rename);
            }
            if any_visual {
                if pill(ui, "Shift time…").clicked() {
                    self.cmds.push(Cmd::Time);
                }
                if pill(ui, "Contact sheet…").clicked() {
                    self.cmds.push(Cmd::Sheet);
                }
                if pill(ui, "Export…").clicked() {
                    self.cmds.push(Cmd::Export);
                }
                if pill(ui, "Rotate left").clicked() {
                    self.cmds.push(Cmd::Rotate(false));
                }
                if pill(ui, "Rotate right").clicked() {
                    self.cmds.push(Cmd::Rotate(true));
                }
            }
            if pill(ui, "Trash").clicked() {
                self.cmds.push(Cmd::Trash);
            }
        });
        ui.add_space(14.0);
        let first_rating = items.first().map(|i| i.rating).unwrap_or(0);
        let same_rating = items.iter().all(|i| i.rating == first_rating);
        let all_rejected = items.iter().all(|i| i.rejected);
        self.rating_row(ui, if same_rating { first_rating } else { 0 }, all_rejected, p);
        ui.add_space(18.0);
        ui.label(egui::RichText::new("IN COMMON").small().color(p.weak));
        ui.add_space(4.0);
        self.common_rows(ui, &ids, p);
    }

    fn common_rows(&mut self, ui: &mut egui::Ui, ids: &[ItemId], p: Palette) {
        let infos: Vec<&ImageInfo> = ids
            .iter()
            .filter_map(|id| self.lib.get(*id))
            .filter_map(|i| i.info.as_ref())
            .collect();
        if infos.is_empty() {
            return;
        }
        let pending = ids
            .iter()
            .filter_map(|id| self.lib.get(*id))
            .filter(|i| i.kind.is_visual() && i.info.is_none())
            .count();
        let mut rows: Vec<(&str, String)> = Vec::new();
        if let Some(v) = common_str(infos.iter().map(|i| i.camera())) {
            rows.push(("Camera", v));
        }
        if let Some(v) = common_str(infos.iter().map(|i| i.lens.clone())) {
            rows.push(("Lens", v));
        }
        let dates: Vec<chrono::NaiveDateTime> = infos.iter().filter_map(|i| i.taken).collect();
        if let (Some(a), Some(b)) = (dates.iter().min(), dates.iter().max()) {
            rows.push(("Taken", date_range(*a, *b)));
        }
        if let Some(v) = common_str(infos.iter().map(|i| (i.width > 0).then(|| format!("{} × {}", i.width, i.height)))) {
            rows.push(("Size", v));
        }
        if let Some(v) = num_range(infos.iter().filter_map(|i| i.iso.map(|x| x as f32)), |x| format!("{x:.0}")) {
            rows.push(("ISO", v));
        }
        if let Some(v) = num_range(infos.iter().filter_map(|i| i.aperture), |x| format!("f/{}", trim_float(x))) {
            rows.push(("Aperture", v));
        }
        if let Some(v) = common_str(infos.iter().map(|i| i.shutter.clone())) {
            rows.push(("Shutter", v));
        }
        if let Some(v) = num_range(infos.iter().filter_map(|i| i.focal), |x| format!("{} mm", trim_float(x))) {
            rows.push(("Focal length", v));
        }
        for (k, v) in rows {
            if kv_row(ui, k, &v, p).clicked() {
                self.cmds.push(Cmd::Copy(v.clone()));
            }
        }
        if pending > 0 {
            ui.label(egui::RichText::new(format!("Reading {pending} more")).small().color(p.weak));
        }
    }

    fn rating_row(&mut self, ui: &mut egui::Ui, rating: u8, rejected: bool, p: Palette) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let size = 18.0;
            let (rect, resp) = ui.allocate_exact_size(vec2(size * 5.0, size), Sense::click());
            let hover = resp
                .hover_pos()
                .map(|pt| (((pt.x - rect.left()) / size).floor() as u8 + 1).min(5));
            let shown = hover.unwrap_or(rating);
            for i in 0..5u8 {
                let c = pos2(rect.left() + size * (i as f32 + 0.5), rect.center().y);
                let filled = i < shown;
                let col = if hover.is_some() { p.text } else if filled { p.strong } else { p.faint };
                paint_star(ui.painter(), c, 6.5, filled, col);
            }
            if resp.clicked() {
                if let Some(h) = hover {
                    self.cmds.push(Cmd::Rating(if h == rating { 0 } else { h }));
                }
            }
            resp.on_hover_text("Rate with 0–5");
            ui.add_space(14.0);
            let txt = egui::RichText::new("Reject").color(if rejected { p.danger } else { p.weak });
            if ui.add(egui::Label::new(txt).sense(Sense::click())).on_hover_text("X").clicked() {
                self.cmds.push(Cmd::Reject);
            }
        });
    }

    // ----- dialogs ----------------------------------------------------------------

    fn dialogs(&mut self, ctx: &egui::Context, p: Palette) {
        let Some(mut dialog) = self.dialog.take() else { return };
        let mut close = false;
        let modal = egui::Modal::new(Id::new("dialog"))
            .backdrop_color(Color32::from_black_alpha(if ctx.style().visuals.dark_mode { 120 } else { 40 }))
            .frame(
                egui::Frame::popup(&ctx.style())
                    .inner_margin(egui::Margin::same(22))
                    .corner_radius(CornerRadius::same(12)),
            );
        let resp = modal.show(ctx, |ui| {
            ui.set_width(460.0);
            match &mut dialog {
                Dialog::Rename(d) => close = self.rename_dialog(ui, d, p),
                Dialog::Time(d) => close = self.time_dialog(ui, d, p),
                Dialog::Export(d) => close = self.export_dialog(ui, d, p),
                Dialog::Sheet(d) => close = self.sheet_dialog(ui, d, p),
            }
        });
        if resp.should_close() {
            close = true;
        }
        if !close {
            self.dialog = Some(dialog);
        }
    }

    fn rename_dialog(&mut self, ui: &mut egui::Ui, d: &mut RenameDlg, p: Palette) -> bool {
        let n = d.ids.len();
        ui.label(egui::RichText::new(format!("Rename {n} {}", plural(n, "file", "files"))).heading());
        ui.label(egui::RichText::new("Files are numbered in their current order.").color(p.weak));
        ui.add_space(14.0);
        let r = ui.add(egui::TextEdit::singleline(&mut d.spec.template).desired_width(f32::INFINITY).font(FontId::proportional(14.0)));
        if r.changed() {
            d.dirty = true;
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            for (tok, label) in ops::TOKENS {
                if ui.add(egui::Button::new(egui::RichText::new(*label).small()).corner_radius(CornerRadius::same(10))).on_hover_text(*tok).clicked() {
                    d.spec.template.push_str(tok);
                    d.dirty = true;
                }
            }
        });
        ui.add_space(12.0);
        egui::Grid::new("rename_opts").num_columns(2).spacing(vec2(14.0, 8.0)).show(ui, |ui| {
            ui.label(egui::RichText::new("Start at").color(p.weak));
            d.dirty |= ui.add(egui::DragValue::new(&mut d.spec.start).range(0..=999_999)).changed();
            ui.end_row();
            ui.label(egui::RichText::new("Digits").color(p.weak));
            d.dirty |= ui.add(egui::DragValue::new(&mut d.spec.digits).range(1..=8)).changed();
            ui.end_row();
            ui.label(egui::RichText::new("Extension").color(p.weak));
            ui.horizontal(|ui| {
                d.dirty |= ui.radio_value(&mut d.spec.ext_case, ExtCase::Lower, "lower").changed();
                d.dirty |= ui.radio_value(&mut d.spec.ext_case, ExtCase::Upper, "UPPER").changed();
                d.dirty |= ui.radio_value(&mut d.spec.ext_case, ExtCase::Keep, "Keep").changed();
            });
            ui.end_row();
        });
        if d.dirty {
            let inputs = self.rename_inputs(&d.ids);
            d.preview = Some(ops::plan_rename(&d.spec, &inputs));
            d.dirty = false;
        }
        ui.add_space(14.0);
        let mut can_apply = false;
        if let Some(prev) = &d.preview {
            egui::Frame::new()
                .fill(p.panel)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                        egui::Grid::new("rename_preview").num_columns(3).spacing(vec2(10.0, 6.0)).show(ui, |ui| {
                            for (old, new) in &prev.rows {
                                ui.label(egui::RichText::new(old).small().color(p.weak));
                                ui.label(egui::RichText::new("→").small().color(p.faint));
                                match new {
                                    Ok(nm) => ui.label(egui::RichText::new(nm).small()),
                                    Err(e) => ui.label(egui::RichText::new(e).small().color(p.danger)),
                                };
                                ui.end_row();
                            }
                        });
                    });
                });
            can_apply = prev.problems == 0 && !prev.moves.is_empty();
            if prev.problems > 0 {
                ui.label(egui::RichText::new(format!("{} {} to fix", prev.problems, plural(prev.problems, "name", "names"))).small().color(p.danger));
            }
        }
        ui.add_space(16.0);
        let mut close = false;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                if primary(ui, "Rename", can_apply).clicked() {
                    close = self.apply_rename(d);
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
        close
    }

    fn apply_rename(&mut self, d: &RenameDlg) -> bool {
        let Some(prev) = &d.preview else { return false };
        match ops::execute_moves(&prev.moves, true) {
            Ok(done) => {
                let count = prev.moves.len();
                self.apply_moves(&done);
                self.undo.push(Undo::Rename(done));
                self.config.rename = d.spec.clone();
                let _ = self.config.save();
                self.notify_undo(format!("Renamed {count} {}", plural(count, "file", "files")));
                true
            }
            Err(e) => {
                self.notify(e);
                false
            }
        }
    }

    fn time_dialog(&mut self, ui: &mut egui::Ui, d: &mut TimeDlg, p: Palette) -> bool {
        let n = d.ids.len();
        ui.label(egui::RichText::new("Shift capture time").heading());
        ui.label(
            egui::RichText::new(format!(
                "Changes the EXIF date of {} {} in place. Useful when the camera clock was off.",
                n,
                plural(n, "image", "images")
            ))
            .color(p.weak),
        );
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.radio_value(&mut d.set_mode, false, "Shift by");
            ui.radio_value(&mut d.set_mode, true, "Set first image to");
        });
        ui.add_space(8.0);
        let secs: Option<i64> = if d.set_mode {
            ui.add(egui::TextEdit::singleline(&mut d.target).hint_text("YYYY-MM-DD HH:MM:SS").desired_width(220.0));
            let parsed = chrono::NaiveDateTime::parse_from_str(d.target.trim(), "%Y-%m-%d %H:%M:%S")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(d.target.trim(), "%Y-%m-%d %H:%M"))
                .ok();
            match (parsed, d.first) {
                (Some(t), Some(f)) => Some((t - f).num_seconds()),
                _ => None,
            }
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.selectable_value(&mut d.negative, false, "Later");
                ui.selectable_value(&mut d.negative, true, "Earlier");
                ui.add_space(8.0);
                for (v, unit, max) in [
                    (&mut d.days, "d", 3650),
                    (&mut d.hours, "h", 23),
                    (&mut d.minutes, "m", 59),
                    (&mut d.seconds, "s", 59),
                ] {
                    ui.add(egui::DragValue::new(v).range(0..=max).suffix(unit));
                }
            });
            let total = d.days * 86400 + d.hours * 3600 + d.minutes * 60 + d.seconds;
            Some(if d.negative { -total } else { total })
        };
        ui.add_space(12.0);
        if let (Some(first), Some(s)) = (d.first, secs) {
            let after = first + chrono::Duration::seconds(s);
            ui.label(egui::RichText::new(format!("{}  →  {}", fmt_date(first), fmt_date(after))).color(p.text));
        }
        if d.with_date < n {
            ui.label(egui::RichText::new(format!("{} without a capture date will be skipped", n - d.with_date)).small().color(p.weak));
        }
        ui.add_space(16.0);
        let mut close = false;
        let valid = secs.is_some_and(|s| s != 0) && d.with_date > 0;
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if primary(ui, "Apply", valid).clicked() {
                let s = secs.unwrap_or(0);
                let mut done = Vec::new();
                let mut err = None;
                for id in &d.ids {
                    let Some(path) = self.lib.get(*id).map(|i| i.path.clone()) else { continue };
                    match ops::shift_time(&path, s) {
                        Ok(true) => done.push(*id),
                        Ok(false) => {}
                        Err(e) => {
                            err.get_or_insert(e);
                        }
                    }
                }
                for id in &done {
                    self.invalidate(*id);
                }
                let count = done.len();
                if count > 0 {
                    self.undo.push(Undo::Time(done, s));
                }
                match err {
                    Some(e) => self.notify(format!("Shifted {count}. Error: {e}")),
                    None => self.notify_undo(format!("Shifted {count} {}", plural(count, "image", "images"))),
                }
                close = true;
            }
            if ui.button("Cancel").clicked() {
                close = true;
            }
        });
        close
    }

    fn export_dialog(&mut self, ui: &mut egui::Ui, d: &mut ExportDlg, p: Palette) -> bool {
        let n = d.ids.len();
        ui.label(egui::RichText::new(format!("Export {n} {}", plural(n, "image", "images"))).heading());
        ui.add_space(14.0);
        let o = &mut d.opts;
        egui::Grid::new("export_opts").num_columns(2).spacing(vec2(14.0, 10.0)).show(ui, |ui| {
            ui.label(egui::RichText::new("Format").color(p.weak));
            ui.horizontal(|ui| {
                for f in [ExportFormat::Jpeg, ExportFormat::Png, ExportFormat::Webp] {
                    ui.selectable_value(&mut o.format, f, f.label());
                }
            });
            ui.end_row();
            ui.label(egui::RichText::new("Long edge").color(p.weak));
            ui.horizontal(|ui| {
                let mut original = o.long_edge.is_none();
                for px in [1080u32, 2048, 3840] {
                    if ui.selectable_label(o.long_edge == Some(px), format!("{px}")).clicked() {
                        o.long_edge = Some(px);
                        original = false;
                    }
                }
                if ui.selectable_label(original, "Original").clicked() {
                    o.long_edge = None;
                }
                if let Some(v) = &mut o.long_edge {
                    ui.add(egui::DragValue::new(v).range(64..=20000).suffix(" px"));
                }
            });
            ui.end_row();
            if o.format == ExportFormat::Jpeg {
                ui.label(egui::RichText::new("Quality").color(p.weak));
                ui.add(egui::Slider::new(&mut o.quality, 40..=100));
                ui.end_row();
            }
            ui.label(egui::RichText::new("Metadata").color(p.weak));
            ui.vertical(|ui| {
                ui.horizontal_wrapped(|ui| {
                    for m in [MetaMode::KeepNoLocation, MetaMode::Keep, MetaMode::Strip] {
                        ui.selectable_value(&mut o.meta, m, m.label());
                    }
                });
                if o.format != ExportFormat::Jpeg && o.meta != MetaMode::Strip {
                    ui.label(egui::RichText::new("Only JPEG keeps metadata").small().color(p.weak));
                }
            });
            ui.end_row();
            ui.label(egui::RichText::new("Save to").color(p.weak));
            ui.horizontal(|ui| {
                if ui.button("Choose…").clicked() {
                    if let Some(dir) = rfd::FileDialog::new().set_directory(&o.dest).pick_folder() {
                        o.dest = dir;
                    }
                }
                ui.add(egui::Label::new(egui::RichText::new(o.dest.display().to_string()).small().color(p.weak)).truncate());
            });
            ui.end_row();
        });
        let has_raw = d.ids.iter().any(|id| self.lib.get(*id).is_some_and(|i| i.kind == Kind::Raw));
        if has_raw {
            ui.add_space(8.0);
            ui.label(egui::RichText::new("RAW files export their embedded camera preview.").small().color(p.weak));
        }
        ui.add_space(16.0);
        let mut close = false;
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if primary(ui, "Export", self.task.is_none()).clicked() {
                self.config.export = d.opts.clone();
                let _ = self.config.save();
                let files: Vec<(PathBuf, Kind)> = d.ids.iter().filter_map(|id| self.lib.get(*id)).map(|i| (i.path.clone(), i.kind)).collect();
                let opts = d.opts.clone();
                let done = Arc::new(AtomicUsize::new(0));
                let (tx, rx) = mpsc::channel();
                let counter = done.clone();
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let mut ok = 0;
                    let mut errors = Vec::new();
                    for (path, kind) in files {
                        match exporter::export_one(&path, kind, &opts) {
                            Ok(_) => ok += 1,
                            Err(e) => errors.push(format!("{}: {e}", file_name(&path))),
                        }
                        counter.fetch_add(1, Ordering::Relaxed);
                        ctx.request_repaint();
                    }
                    let _ = tx.send(TaskDone::Export { ok, errors, dest: opts.dest });
                    ctx.request_repaint();
                });
                self.task = Some(Task { label: "Exporting", total: n, done, rx });
                close = true;
            }
            if ui.button("Cancel").clicked() {
                close = true;
            }
        });
        close
    }

    fn sheet_dialog(&mut self, ui: &mut egui::Ui, d: &mut SheetDlg, p: Palette) -> bool {
        let n = d.ids.len();
        ui.label(egui::RichText::new("Contact sheet").heading());
        ui.label(egui::RichText::new(format!("{n} {} in their current order, as PDF.", plural(n, "image", "images"))).color(p.weak));
        ui.add_space(14.0);
        let o = &mut d.opts;
        egui::Grid::new("sheet_opts").num_columns(2).spacing(vec2(14.0, 10.0)).show(ui, |ui| {
            ui.label(egui::RichText::new("Title").color(p.weak));
            ui.add(egui::TextEdit::singleline(&mut o.title).desired_width(260.0));
            ui.end_row();
            ui.label(egui::RichText::new("Columns").color(p.weak));
            ui.add(egui::Slider::new(&mut o.columns, 2..=8));
            ui.end_row();
            ui.label(egui::RichText::new("Page").color(p.weak));
            ui.horizontal(|ui| {
                ui.selectable_value(&mut o.page, PageSize::A4, "A4");
                ui.selectable_value(&mut o.page, PageSize::Letter, "Letter");
                ui.add_space(8.0);
                ui.selectable_value(&mut o.landscape, false, "Portrait");
                ui.selectable_value(&mut o.landscape, true, "Landscape");
            });
            ui.end_row();
            ui.label(egui::RichText::new("Captions").color(p.weak));
            ui.checkbox(&mut o.captions, "File names");
            ui.end_row();
        });
        ui.add_space(16.0);
        let mut close = false;
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if primary(ui, "Save PDF…", self.task.is_none()).clicked() {
                let mut saved = d.opts.clone();
                saved.title = String::new();
                self.config.sheet = saved;
                let _ = self.config.save();
                let default_name = format!("{} contact sheet.pdf", if d.opts.title.trim().is_empty() { "Tower".to_string() } else { d.opts.title.trim().to_string() });
                let mut dlg = rfd::FileDialog::new().set_file_name(&default_name).add_filter("PDF", &["pdf"]);
                if let Some(dir) = &self.lib.dir {
                    dlg = dlg.set_directory(dir);
                }
                if let Some(out) = dlg.save_file() {
                    let files: Vec<(PathBuf, Kind)> = d.ids.iter().filter_map(|id| self.lib.get(*id)).map(|i| (i.path.clone(), i.kind)).collect();
                    let opts = d.opts.clone();
                    let done = Arc::new(AtomicUsize::new(0));
                    let counter = done.clone();
                    let (tx, rx) = mpsc::channel();
                    let ctx = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let res = contact_sheet::build(&files, &opts, &out, |k| {
                            counter.store(k, Ordering::Relaxed);
                            ctx.request_repaint();
                        });
                        let _ = tx.send(TaskDone::Sheet(res.map(|_| out)));
                        ctx.request_repaint();
                    });
                    self.task = Some(Task { label: "Building contact sheet", total: n, done, rx });
                    close = true;
                }
            }
            if ui.button("Cancel").clicked() {
                close = true;
            }
        });
        close
    }

    // ----- toast & drag ghost ---------------------------------------------------------

    fn toast(&mut self, ctx: &egui::Context, p: Palette) {
        let (text, undo, reveal) = if let Some(t) = &self.task {
            (
                format!("{} {} of {}", t.label, t.done.load(Ordering::Relaxed), t.total),
                false,
                None,
            )
        } else if let Some(t) = &self.toast {
            let age = t.at.elapsed();
            let life = if t.undo || t.reveal.is_some() { 6.0 } else { 2.5 };
            if age.as_secs_f32() > life {
                self.toast = None;
                return;
            }
            ctx.request_repaint_after(Duration::from_millis(250));
            (t.text.clone(), t.undo, t.reveal.clone())
        } else {
            return;
        };
        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("toast"))
            .order(egui::Order::Foreground)
            .anchor(Align2::LEFT_BOTTOM, vec2(18.0, -18.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(p.strong)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_max_width(screen.width() * 0.6);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(text).color(p.canvas));
                            if undo && !self.undo.is_empty() {
                                ui.add_space(8.0);
                                if ui.add(egui::Label::new(egui::RichText::new("Undo").strong().color(p.canvas)).sense(Sense::click())).clicked() {
                                    self.cmds.push(Cmd::Undo);
                                    self.toast = None;
                                }
                            }
                            if let Some(path) = reveal {
                                ui.add_space(8.0);
                                if ui.add(egui::Label::new(egui::RichText::new(reveal_label()).strong().color(p.canvas)).sense(Sense::click())).clicked() {
                                    let _ = exporter::reveal_file_in_finder(&path);
                                    self.toast = None;
                                }
                            }
                        });
                    });
            });
    }

    fn drag_ghost(&self, ctx: &egui::Context, p: Palette) {
        let Some(r) = &self.reorder else { return };
        if r.target.is_none() {
            return;
        }
        let Some(pt) = ctx.pointer_interact_pos() else { return };
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::new("ghost")));
        let size = 72.0;
        let bx = Rect::from_min_size(pt + vec2(14.0, 10.0), vec2(size * 1.4, size));
        if let Some(tex) = r.ids.first().and_then(|id| self.slots.get(id)).and_then(|s| s.tex.as_ref()) {
            let img = fit_rect(bx, tex.size_vec2());
            if r.ids.len() > 1 {
                painter.rect_filled(img.translate(vec2(5.0, 5.0)), CornerRadius::same(3), p.faint);
            }
            painter.image(tex.id(), img, UV, Color32::from_white_alpha(230));
        } else {
            painter.rect_filled(bx, CornerRadius::same(3), p.tile);
        }
        if r.ids.len() > 1 {
            let c = bx.right_top() + vec2(-2.0, 2.0);
            painter.circle_filled(c, 11.0, p.strong);
            painter.text(c, Align2::CENTER_CENTER, r.ids.len().to_string(), FontId::proportional(11.0), p.canvas);
        }
    }
}

impl eframe::App for TowerApp {
    #[cfg(debug_assertions)]
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(sc) = &mut self.script {
            sc.feed(raw);
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.frame += 1;
        if self.applied_theme != Some(self.config.theme) {
            ctx.set_theme(match self.config.theme {
                AppTheme::System => egui::ThemePreference::System,
                AppTheme::Dark => egui::ThemePreference::Dark,
                AppTheme::Light => egui::ThemePreference::Light,
            });
            self.applied_theme = Some(self.config.theme);
        }
        let p = theme::palette(ctx);

        self.poll(ctx);
        #[cfg(debug_assertions)]
        self.run_script(ctx);
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused && !self.was_focused && self.lib.dir.is_some() {
            self.refresh();
        }
        self.was_focused = focused;
        self.handle_drops(ctx);
        self.compute_view();
        self.handle_keys(ctx);
        self.run_cmds(ctx);
        self.compute_view();
        if self.sel.focus.is_some_and(|f| !self.view_ids.contains(&f)) && self.config.view == ViewMode::Film {
            self.sel.focus = self.view_ids.first().copied();
        }
        self.request_meta();
        self.update_full_requests();

        let title = match &self.lib.dir {
            Some(_) => format!("{} · Tower", self.folder_name()),
            None => "Tower".into(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }

        egui::TopBottomPanel::top("top")
            .exact_height(46.0)
            .frame(egui::Frame::new().fill(p.canvas).inner_margin(egui::Margin::symmetric(16, 0)))
            .show_separator_line(false)
            .show(ctx, |ui| self.top_bar(ui, p));

        if self.lib.dir.is_some() {
            egui::SidePanel::right("side")
                .resizable(true)
                .default_width(320.0)
                .width_range(260.0..=520.0)
                .show_separator_line(false)
                .frame(egui::Frame::new().fill(p.canvas).inner_margin(egui::Margin { left: 0, right: 12, top: 2, bottom: 12 }))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(p.panel)
                        .stroke(Stroke::new(1.0_f32, p.hover))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(egui::Margin { left: 20, right: 14, top: 18, bottom: 6 })
                        .show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            self.sidebar(ui, p);
                        });
                });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.canvas))
            .show(ctx, |ui| {
                if self.lib.dir.is_none() {
                    self.empty_state(ui, p);
                } else if self.config.view == ViewMode::Grid {
                    self.grid(ui, p);
                } else {
                    self.filmstrip(ui, p);
                }
            });

        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::new("drop")));
            let r = ctx.screen_rect().shrink(10.0);
            painter.rect_filled(r, CornerRadius::same(12), p.canvas.gamma_multiply(0.85));
            painter.rect_stroke(r, CornerRadius::same(12), Stroke::new(1.5_f32, p.weak), StrokeKind::Inside);
            painter.text(r.center(), Align2::CENTER_CENTER, "Drop to open", FontId::proportional(16.0), p.text);
        }

        self.dialogs(ctx, p);
        self.toast(ctx, p);
        self.drag_ghost(ctx, p);
        self.evict_thumbs();
        self.run_cmds(ctx);

        if self.lib.dirty && self.last_save.elapsed() > Duration::from_secs(1) {
            self.lib.save();
            self.last_save = Instant::now();
        } else if self.lib.dirty {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.lib.save();
        let _ = self.config.save();
    }
}

// ---------------------------------------------------------------------------
// Drawing helpers
// ---------------------------------------------------------------------------

fn job_for(it: &Item) -> Job {
    Job {
        id: it.id,
        path: it.path.clone(),
        kind: it.kind,
        size: it.size,
        modified: it.modified,
    }
}

fn fit_rect(bx: Rect, size: Vec2) -> Rect {
    if size.x <= 0.0 || size.y <= 0.0 {
        return bx;
    }
    let k = (bx.width() / size.x).min(bx.height() / size.y);
    Rect::from_center_size(bx.center(), size * k)
}

/// Draws a thumbnail fitted into `bx`; returns the rect the image occupies.
fn paint_thumb(painter: &egui::Painter, bx: Rect, tex: Option<&TextureHandle>, item: &Item, p: Palette, dim: bool) -> Rect {
    let tint = if dim { Color32::from_white_alpha(80) } else { Color32::WHITE };
    if let Some(t) = tex {
        let r = fit_rect(bx, t.size_vec2());
        painter.image(t.id(), r, UV, tint);
        return r;
    }
    let aspect = item
        .info
        .as_ref()
        .filter(|i| i.width > 0 && i.height > 0)
        .map(|i| vec2(i.width as f32, i.height as f32))
        .unwrap_or(vec2(3.0, 2.0));
    let r = if item.kind.is_visual() { fit_rect(bx, aspect) } else { fit_rect(bx, vec2(3.0, 4.0)).shrink(bx.height() * 0.06) };
    painter.rect_filled(r, CornerRadius::same(3), if dim { p.tile.gamma_multiply(0.5) } else { p.tile });
    if !item.kind.is_visual() {
        let size = (r.width() * 0.18).clamp(10.0, 22.0);
        painter.text(r.center(), Align2::CENTER_CENTER, item.ext.to_uppercase(), FontId::proportional(size), p.weak);
    }
    r
}

fn paint_caption(ui: &egui::Ui, painter: &egui::Painter, item: &Item, rect: Rect, selected: bool, p: Palette) {
    let stars_w = if item.rating > 0 { item.rating as f32 * 9.0 + 6.0 } else if item.rejected { 16.0 } else { 0.0 };
    let color = if selected { p.text } else { p.weak };
    let mut job = egui::text::LayoutJob::simple_singleline(item.name.clone(), FontId::proportional(11.5), color);
    job.wrap = egui::text::TextWrapping {
        max_width: (rect.width() - stars_w).max(10.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    let galley = ui.fonts(|f| f.layout_job(job));
    let x = rect.center().x - (galley.size().x + stars_w) / 2.0;
    painter.galley(pos2(x, rect.top()), galley.clone(), color);
    let sx = x + galley.size().x + 6.0;
    let cy = rect.top() + galley.size().y / 2.0;
    if item.rejected {
        let c = pos2(sx + 4.0, cy);
        let s = Stroke::new(1.3_f32, p.danger);
        painter.line_segment([c + vec2(-3.5, -3.5), c + vec2(3.5, 3.5)], s);
        painter.line_segment([c + vec2(-3.5, 3.5), c + vec2(3.5, -3.5)], s);
    } else if item.rating > 0 {
        paint_stars_row(painter, pos2(sx + item.rating as f32 * 4.5, cy), item.rating, 3.6, color, false);
    }
}

/// Which star (1..=5) of a row centered at `center` is under `pt`.
fn star_hit(center: Pos2, step: f32, pt: Pos2) -> Option<u8> {
    if (pt.y - center.y).abs() > step * 0.7 {
        return None;
    }
    let idx = ((pt.x - (center.x - 2.5 * step)) / step).floor();
    (0.0..5.0).contains(&idx).then(|| idx as u8 + 1)
}

fn paint_rating(painter: &egui::Painter, center: Pos2, n: u8, r: f32, step: f32, filled: Color32, empty: Color32) {
    for i in 0..5u8 {
        let c = pos2(center.x + (i as f32 - 2.0) * step, center.y);
        if i < n {
            paint_star(painter, c, r, true, filled);
        } else {
            paint_star(painter, c, r, false, empty);
        }
    }
}

fn paint_stars_row(painter: &egui::Painter, center: Pos2, n: u8, r: f32, color: Color32, _centered: bool) {
    let step = r * 2.5;
    let start = center.x - (n as f32 - 1.0) * step / 2.0;
    for i in 0..n {
        paint_star(painter, pos2(start + i as f32 * step, center.y), r, true, color);
    }
}

fn paint_star(painter: &egui::Painter, c: Pos2, r: f32, filled: bool, color: Color32) {
    let pts: Vec<Pos2> = (0..10)
        .map(|i| {
            let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
            let rr = if i % 2 == 0 { r } else { r * 0.45 };
            c + vec2(a.cos(), a.sin()) * rr
        })
        .collect();
    if filled {
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(c, color);
        for pt in &pts {
            mesh.colored_vertex(*pt, color);
        }
        for i in 0..10u32 {
            mesh.add_triangle(0, 1 + i, 1 + (i + 1) % 10);
        }
        painter.add(Shape::mesh(mesh));
    } else {
        painter.add(Shape::closed_line(pts, Stroke::new(1.0_f32, color)));
    }
}

fn kv_row(ui: &mut egui::Ui, key: &str, value: &str, p: Palette) -> egui::Response {
    let w = ui.available_width();
    let key_w = (w * 0.38).min(124.0);
    let resp = ui
        .horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            ui.allocate_ui_with_layout(vec2(key_w, 16.0), egui::Layout::left_to_right(Align::Min), |ui| {
                ui.set_min_width(key_w);
                ui.add(egui::Label::new(egui::RichText::new(key).size(12.0).color(p.weak)).truncate());
            });
            ui.add(egui::Label::new(egui::RichText::new(value).size(12.0)).wrap());
        })
        .response;
    let resp = resp.interact(Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(resp.rect.expand2(vec2(6.0, 1.0)), CornerRadius::same(4), p.hover.gamma_multiply(0.6));
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.on_hover_text("Click to copy")
}

fn fact_lines(ui: &mut egui::Ui, info: &ImageInfo, p: Palette) {
    let mut lines: Vec<String> = Vec::new();
    if let Some(c) = info.camera() {
        lines.push(c);
    }
    if let Some(l) = &info.lens {
        lines.push(l.clone());
    }
    let mut expo = Vec::new();
    if let Some(s) = &info.shutter {
        expo.push(s.clone());
    }
    if let Some(a) = info.aperture {
        expo.push(format!("f/{}", trim_float(a)));
    }
    if let Some(i) = info.iso {
        expo.push(format!("ISO {i}"));
    }
    if let Some(f) = info.focal {
        expo.push(format!("{} mm", trim_float(f)));
    }
    if !expo.is_empty() {
        lines.push(expo.join("   "));
    }
    if let Some(t) = info.taken {
        lines.push(fmt_date(t));
    }
    for (i, l) in lines.into_iter().enumerate() {
        ui.label(egui::RichText::new(l).color(if i == 0 { p.text } else { p.weak }));
    }
}

/// "Smile   Any  Smiling  Not" as a compact one-of-three row.
fn tri_row(ui: &mut egui::Ui, label: &str, v: &mut Tri, names: [&str; 2], p: Palette) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let (r, _) = ui.allocate_exact_size(vec2(44.0, 22.0), Sense::hover());
        ui.painter().text(r.left_center(), Align2::LEFT_CENTER, label, FontId::proportional(13.0), p.weak);
        for (t, name) in [(Tri::Any, "Any"), (Tri::Yes, names[0]), (Tri::No, names[1])] {
            if ui.selectable_label(*v == t, name).clicked() {
                *v = t;
            }
        }
    });
}

fn segment(ui: &mut egui::Ui, label: &str, active: bool, p: Palette) -> egui::Response {
    let text = egui::RichText::new(label).color(if active { p.strong } else { p.weak });
    let text = if active { text.strong() } else { text };
    ui.add(egui::Button::new(text).frame(false).min_size(vec2(44.0, 26.0)))
}

fn pill(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(egui::Button::new(egui::RichText::new(label).size(12.0)).corner_radius(CornerRadius::same(13)).min_size(vec2(0.0, 26.0)))
}

fn primary(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let p = theme::palette(ui.ctx());
    let btn = egui::Button::new(egui::RichText::new(label).color(p.canvas))
        .fill(p.strong)
        .corner_radius(CornerRadius::same(6))
        .min_size(vec2(84.0, 28.0));
    ui.add_enabled(enabled, btn)
}

fn autoscroll(ui: &egui::Ui, pt: Pos2, clip: Rect, vertical: bool) {
    let edge = 48.0;
    let speed = 14.0;
    let d = if vertical {
        if pt.y < clip.top() + edge {
            vec2(0.0, speed)
        } else if pt.y > clip.bottom() - edge {
            vec2(0.0, -speed)
        } else {
            Vec2::ZERO
        }
    } else if pt.x < clip.left() + edge {
        vec2(speed, 0.0)
    } else if pt.x > clip.right() - edge {
        vec2(-speed, 0.0)
    } else {
        Vec2::ZERO
    };
    if d != Vec2::ZERO {
        ui.scroll_with_delta(d);
        ui.ctx().request_repaint();
    }
}

fn subfolders(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir() && !file_name(p).starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| natural_cmp(&file_name(a), &file_name(b)));
    v
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| p.display().to_string())
}

fn plural<'a>(n: usize, one: &'a str, many: &'a str) -> &'a str {
    if n == 1 {
        one
    } else {
        many
    }
}

fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Show in Finder"
    } else if cfg!(target_os = "windows") {
        "Show in Explorer"
    } else {
        "Show in folder"
    }
}

pub fn human_size(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1000.0 && i < U.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn trim_float(x: f32) -> String {
    let s = format!("{x:.1}");
    s.trim_end_matches(".0").to_string()
}

fn fmt_date(d: chrono::NaiveDateTime) -> String {
    d.format("%-d %b %Y, %H:%M:%S").to_string()
}

fn date_range(a: chrono::NaiveDateTime, b: chrono::NaiveDateTime) -> String {
    if a == b {
        return fmt_date(a);
    }
    if a.date() == b.date() {
        let f = if a.format("%H:%M").to_string() == b.format("%H:%M").to_string() { "%H:%M:%S" } else { "%H:%M" };
        format!("{}, {} to {}", a.format("%-d %b %Y"), a.format(f), b.format(f))
    } else {
        format!("{} to {}", a.format("%-d %b %Y"), b.format("%-d %b %Y"))
    }
}

fn common_str(values: impl Iterator<Item = Option<String>>) -> Option<String> {
    let vals: Vec<String> = values.flatten().collect();
    let first = vals.first()?.clone();
    if vals.iter().all(|v| *v == first) {
        Some(first)
    } else {
        Some("Mixed".into())
    }
}

fn num_range(values: impl Iterator<Item = f32>, fmt: impl Fn(f32) -> String) -> Option<String> {
    let v: Vec<f32> = values.collect();
    let lo = v.iter().cloned().fold(f32::INFINITY, f32::min);
    let hi = v.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    if v.is_empty() {
        None
    } else if (hi - lo).abs() < 1e-3 {
        Some(fmt(lo))
    } else {
        Some(format!("{} to {}", fmt(lo), fmt(hi)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_geometry_hits_and_insertion() {
        let g = GridGeo::new(1000.0, 200.0, true);
        assert!(g.cols >= 3);
        let n = 10;
        let c = g.cell(4).center();
        assert_eq!(g.hit(c, n), Some(4));
        // Left half of cell 4 inserts before it, right half after it.
        let left = pos2(g.cell(4).left() + 5.0, c.y);
        let right = pos2(g.cell(4).right() - 5.0, c.y);
        assert_eq!(g.insertion(left, n), 4);
        assert_eq!(g.insertion(right, n), 5);
        // Below the last row clamps to the end.
        assert_eq!(g.insertion(pos2(c.x, 10_000.0), n), n);
    }

    #[test]
    fn ranges_and_sizes() {
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(41_370_352), "41.4 MB");
        assert_eq!(num_range([100.0, 400.0].into_iter(), |x| format!("{x:.0}")).unwrap(), "100 to 400");
        assert_eq!(common_str([Some("a".into()), None, Some("a".into())].into_iter()).unwrap(), "a");
        assert_eq!(common_str([Some("a".into()), Some("b".into())].into_iter()).unwrap(), "Mixed");
    }
}

#[cfg(test)]
mod people_tests {
    use super::*;
    use crate::faces::Face;

    fn faces(list: &[(bool, bool)]) -> Faces {
        Faces {
            faces: list
                .iter()
                .map(|&(smile, eyes_closed)| Face { x: 0.0, y: 0.0, w: 0.1, h: 0.1, smile, eyes_closed })
                .collect(),
        }
    }

    #[test]
    fn toggles_combine_over_every_face() {
        let both = PeopleFilter { smile: Tri::Yes, eyes: Tri::Yes };
        let open = PeopleFilter { smile: Tri::Any, eyes: Tri::Yes };
        let closed = PeopleFilter { smile: Tri::Any, eyes: Tri::No };
        let not_smiling = PeopleFilter { smile: Tri::No, eyes: Tri::Any };
        let group = faces(&[(true, false), (false, true)]);
        assert!(closed.keep(Some(&group)) && not_smiling.keep(Some(&group)));
        assert!(!open.keep(Some(&group)) && !PeopleFilter::SMILING.keep(Some(&group)));
        assert!(!closed.keep(Some(&faces(&[]))));
        assert!(PeopleFilter::ANY.keep(None));
        assert!(!both.keep(None));
        assert!(!both.keep(Some(&faces(&[]))));
        assert!(both.keep(Some(&faces(&[(true, false), (true, false)]))));
        assert!(!both.keep(Some(&faces(&[(true, false), (true, true)]))));
        assert!(!both.keep(Some(&faces(&[(true, false), (false, false)]))));
        assert!(open.keep(Some(&faces(&[(false, false)]))));
        assert!(!PeopleFilter::SMILING.keep(Some(&faces(&[(false, false)]))));
    }
}
