//! Desktop GUI for zspace: treemap drill-down, snapshot timeline, changes with preview.

mod treemap;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use eframe::egui::{self, Align2, Color32, FontId, Id, Rect, RichText, Sense, Stroke, StrokeKind, pos2, vec2};
use zspace_core::analysis::{age, compression_text, dedup_text, human, now, sharing_notes, utc_stamp};
use zspace_core::model::pool_of;
use zspace_core::{
    Breakdown, Category, Danger, Dataset, Finding, Kind, Level, LimitProp, Op, Pool, Preview, SnapSpec, SortKey,
    ZfsSource, model,
};

/// `sudo` applies to hosts added from the GUI; `focus` is the dataset to open first.
pub fn run(sources: Vec<Arc<ZfsSource>>, sudo: bool, focus: Option<String>) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_title("zspace"),
        ..Default::default()
    };
    eframe::run_native(
        "zspace",
        options,
        Box::new(move |cc| {
            let mut app = GuiApp::new(sources, sudo, cc.egui_ctx.clone());
            app.selected = focus.clone();
            app.focus = focus;
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}

/// How long something has been running, for the user waiting for it.
fn waited(since: Instant) -> String {
    zspace_core::analysis::elapsed(since.elapsed())
}

fn color(c: Category) -> Color32 {
    let (r, g, b) = c.rgb();
    Color32::from_rgb(r, g, b)
}

struct HostData {
    pools: Vec<Pool>,
    roots: Vec<Dataset>,
}

enum Msg {
    Loaded {
        host: usize,
        result: Result<HostData, String>,
    },
    Connected {
        task: u64,
        result: Result<Arc<ZfsSource>, String>,
    },
    Reclaim {
        generation: u64,
        result: Result<u64, String>,
    },
    Previewed {
        task: u64,
        host: usize,
        ops: Vec<Op>,
        result: Result<Vec<Preview>, String>,
    },
    Applied {
        host: usize,
        result: Result<String, String>,
    },
}

enum Dialog {
    None,
    Error(String),
    /// Waiting for the answer of `task`. Closing the dialog abandons it: a late answer is
    /// ignored, except that of a change, which goes on and is reported when done.
    Busy {
        text: String,
        since: Instant,
        task: u64,
        change: bool,
    },
    Confirm {
        host: usize,
        ops: Vec<Op>,
        previews: Vec<Preview>,
        danger: Danger,
        typed: String,
    },
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Details,
    Snapshots,
    Why,
}

enum Reclaim {
    None,
    Pending,
    Done(u64),
    Failed(String),
}

/// Colours of a tile: a dataset with children is shown by what its whole
/// subtree holds (data, snapshots, reservations) rather than as plain "children".
fn tile_breakdown(d: &Dataset) -> Breakdown {
    if d.children.is_empty() {
        Breakdown::of(d)
    } else {
        Breakdown::recursive(d)
    }
}

/// One rectangle of the treemap.
struct Tile {
    label: String,
    breakdown: Breakdown,
    bytes: u64,
    /// Dataset this tile stands for.
    dataset: String,
    /// Clicking twice drills into it.
    drillable: bool,
}

struct GuiApp {
    ctx: egui::Context,
    sudo: bool,
    sources: Vec<Arc<ZfsSource>>,
    host: usize,
    data: Vec<Option<HostData>>,
    /// Since when each host is being read.
    loading: Vec<Option<Instant>>,
    /// Dataset whose children the treemap shows; `None` = all pools.
    focus: Option<String>,
    selected: Option<String>,
    sort: SortKey,
    tab: Tab,
    marked: BTreeSet<String>,
    reclaim: Reclaim,
    generation: u64,
    new_host: String,
    new_snap: String,
    recursive_snap: bool,
    limits: [String; 4],
    limits_for: Option<String>,
    dialog: Dialog,
    task: u64,
    status: String,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl GuiApp {
    fn new(sources: Vec<Arc<ZfsSource>>, sudo: bool, ctx: egui::Context) -> GuiApp {
        let (tx, rx) = channel();
        let n = sources.len();
        let mut app = GuiApp {
            ctx,
            sudo,
            sources,
            host: 0,
            data: (0..n).map(|_| None).collect(),
            loading: vec![None; n],
            focus: None,
            selected: None,
            sort: SortKey::Used,
            tab: Tab::Details,
            marked: BTreeSet::new(),
            reclaim: Reclaim::None,
            generation: 0,
            new_host: String::new(),
            new_snap: String::new(),
            recursive_snap: false,
            limits: Default::default(),
            limits_for: None,
            dialog: Dialog::None,
            task: 0,
            status: String::new(),
            tx,
            rx,
        };
        for h in 0..n {
            app.load(h);
        }
        app
    }

    /// Run `f` on a thread and deliver its message, waking the UI.
    fn spawn(&self, f: impl FnOnce() -> Msg + Send + 'static) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(f());
            ctx.request_repaint();
        });
    }

    /// Show the waiting dialog and return the number its answer has to carry.
    fn busy(&mut self, text: String, change: bool) -> u64 {
        self.task += 1;
        self.dialog = Dialog::Busy {
            text,
            since: Instant::now(),
            task: self.task,
            change,
        };
        self.task
    }

    /// Whether the waiting dialog of this task is still open.
    fn waits_for(&self, id: u64) -> bool {
        matches!(self.dialog, Dialog::Busy { task, .. } if task == id)
    }

    fn load(&mut self, host: usize) {
        self.loading[host] = Some(Instant::now());
        let src = self.sources[host].clone();
        self.spawn(move || {
            let result = (|| {
                Ok(HostData {
                    pools: src.pools()?,
                    roots: src.tree(None)?,
                })
            })()
            .map_err(|e: zspace_core::Error| e.to_string());
            Msg::Loaded { host, result }
        });
    }

    fn roots(&self) -> &[Dataset] {
        self.data[self.host].as_ref().map(|d| d.roots.as_slice()).unwrap_or(&[])
    }

    fn find(&self, name: &str) -> Option<&Dataset> {
        model::find(self.roots(), name)
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Loaded { host, result } => {
                self.loading[host] = None;
                let warnings = self.sources[host].take_warnings();
                if !warnings.is_empty() {
                    self.status = format!("warning: {}", warnings.join("; "));
                }
                match result {
                    Ok(d) => {
                        self.data[host] = Some(d);
                        if host != self.host {
                            return;
                        }
                        if self.focus.as_ref().is_some_and(|f| self.find(f).is_none()) {
                            self.focus = None;
                        }
                        if self.selected.as_ref().is_some_and(|s| self.find(s).is_none()) {
                            self.selected = None;
                        }
                        self.limits_for = None;
                    }
                    Err(e) => self.dialog = Dialog::Error(format!("{}: {e}", self.sources[host].host())),
                }
            }
            Msg::Connected { task, .. } | Msg::Previewed { task, .. } if !self.waits_for(task) => {}
            Msg::Connected { result, .. } => match result {
                Ok(src) => {
                    self.dialog = Dialog::None;
                    self.sources.push(src);
                    self.data.push(None);
                    self.loading.push(None);
                    let h = self.sources.len() - 1;
                    self.switch_host(h);
                    self.load(h);
                }
                Err(e) => self.dialog = Dialog::Error(e),
            },
            Msg::Reclaim { generation, result } => {
                if generation == self.generation {
                    self.reclaim = match result {
                        Ok(b) => Reclaim::Done(b),
                        Err(e) => Reclaim::Failed(e),
                    };
                }
            }
            Msg::Previewed { host, ops, result, .. } => {
                self.dialog = match result {
                    Ok(previews) => {
                        let danger = ops.iter().map(Op::danger).max().unwrap_or(Danger::Normal);
                        Dialog::Confirm {
                            host,
                            ops,
                            previews,
                            danger,
                            typed: String::new(),
                        }
                    }
                    Err(e) => Dialog::Error(e),
                }
            }
            Msg::Applied { host, result } => {
                match result {
                    Ok(s) => {
                        self.status = s;
                        // Unless it was hidden and something else is open by now.
                        if matches!(self.dialog, Dialog::Busy { change: true, .. }) {
                            self.dialog = Dialog::None;
                        }
                    }
                    Err(e) => self.dialog = Dialog::Error(e),
                }
                self.marked.clear();
                self.reclaim = Reclaim::None;
                self.load(host);
            }
        }
    }

    fn switch_host(&mut self, h: usize) {
        self.host = h;
        self.focus = None;
        self.select(None);
    }

    fn select(&mut self, name: Option<String>) {
        if self.selected != name {
            self.selected = name;
            self.marked.clear();
            self.reclaim = Reclaim::None;
            self.generation += 1;
        }
    }

    fn preview(&mut self, ops: Vec<Op>) {
        if let Some(e) = ops.iter().find_map(|o| o.validate().err()) {
            self.dialog = Dialog::Error(e.to_string());
            return;
        }
        let host = self.host;
        let task = self.busy(format!("collecting preview from {}…", self.sources[host].host()), false);
        let src = self.sources[host].clone();
        self.spawn(move || {
            let result = ops
                .iter()
                .map(|o| o.preview(&src))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string());
            Msg::Previewed {
                task,
                host,
                ops,
                result,
            }
        });
    }

    fn apply(&mut self, host: usize, ops: Vec<Op>) {
        self.busy(format!("applying on {}…", self.sources[host].host()), true);
        let src = self.sources[host].clone();
        self.spawn(move || {
            let result = ops
                .iter()
                .try_for_each(|o| o.apply(&src))
                .map(|_| format!("done: {}", ops.iter().map(Op::summary).collect::<Vec<_>>().join("; ")))
                .map_err(|e| e.to_string());
            Msg::Applied { host, result }
        });
    }

    fn refresh_reclaim(&mut self, dataset: &Dataset) {
        self.generation += 1;
        if self.marked.is_empty() {
            self.reclaim = Reclaim::None;
            return;
        }
        self.reclaim = Reclaim::Pending;
        let spec = SnapSpec::List(
            dataset
                .snapshots
                .iter()
                .filter(|s| self.marked.contains(&s.name))
                .map(|s| s.name.clone())
                .collect(),
        );
        let (name, generation, src) = (dataset.name.clone(), self.generation, self.sources[self.host].clone());
        self.spawn(move || Msg::Reclaim {
            generation,
            result: src.reclaim(&name, &spec).map_err(|e| e.to_string()),
        });
    }

    fn tiles(&self) -> Vec<Tile> {
        let mut tiles = Vec::new();
        match self.focus.as_ref().and_then(|f| self.find(f)) {
            None => {
                for r in self.roots() {
                    tiles.push(Tile {
                        label: r.name.clone(),
                        breakdown: tile_breakdown(r),
                        bytes: r.props.used,
                        dataset: r.name.clone(),
                        drillable: !r.children.is_empty(),
                    });
                }
            }
            Some(f) => {
                // The focus dataset's own data and snapshots get a tile next to its children.
                let mut own = Breakdown::of(f);
                own.children = 0;
                if own.total() > 0 {
                    tiles.push(Tile {
                        label: format!("({} itself)", f.short_name()),
                        breakdown: own,
                        bytes: own.total(),
                        dataset: f.name.clone(),
                        drillable: false,
                    });
                }
                for c in &f.children {
                    tiles.push(Tile {
                        label: c.short_name().to_string(),
                        breakdown: tile_breakdown(c),
                        bytes: c.props.used,
                        dataset: c.name.clone(),
                        drillable: !c.children.is_empty(),
                    });
                }
            }
        }
        tiles
    }

    // ---------------------------------------------------------------- panels

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("zspace");
            ui.separator();
            let mut host = self.host;
            egui::ComboBox::from_id_salt("host")
                .selected_text(self.sources[self.host].host())
                .show_ui(ui, |ui| {
                    for (i, s) in self.sources.iter().enumerate() {
                        ui.selectable_value(&mut host, i, s.host());
                    }
                });
            if host != self.host {
                self.switch_host(host);
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.new_host)
                    .hint_text("user@host")
                    .desired_width(140.0),
            );
            if ui.button("Add host").clicked() && !self.new_host.trim().is_empty() {
                let target = self.new_host.trim().to_string();
                let sudo = self.sudo;
                self.new_host.clear();
                let task = self.busy(format!("connecting to {target}…"), false);
                self.spawn(move || {
                    // Only see whether the host answers; reading it can take minutes.
                    let result = ZfsSource::connect(Some(&target), sudo)
                        .and_then(|s| s.probe().map(|_| Arc::new(s)))
                        .map_err(|e| e.to_string());
                    Msg::Connected { task, result }
                });
            }
            let loading = self.loading[self.host];
            if ui
                .add_enabled(loading.is_none(), egui::Button::new("⟳ Refresh"))
                .clicked()
            {
                self.load(self.host);
            }
            if let Some(since) = loading {
                ui.spinner();
                ui.weak(waited(since));
            }
            ui.separator();
            for c in Category::ALL {
                ui.label(RichText::new("■").color(color(c)));
                ui.label(c.label());
            }
        });
        ui.horizontal(|ui| {
            if ui.link("all pools").clicked() {
                self.focus = None;
            }
            if let Some(f) = self.focus.clone() {
                let mut acc = String::new();
                for part in f.split('/') {
                    if !acc.is_empty() {
                        acc.push('/');
                    }
                    acc.push_str(part);
                    ui.label("›");
                    if ui.link(part).clicked() {
                        self.focus = Some(acc.clone());
                    }
                }
            }
            if !self.status.is_empty() {
                ui.separator();
                ui.label(RichText::new(&self.status).weak());
            }
        });
    }

    fn side_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Pools");
        let pools: Vec<Pool> = self.data[self.host]
            .as_ref()
            .map(|d| d.pools.clone())
            .unwrap_or_default();
        for p in &pools {
            ui.horizontal(|ui| {
                if ui.link(&p.name).clicked() {
                    self.focus = Some(p.name.clone());
                }
                ui.label(RichText::new(&p.health).small());
            });
            ui.add(
                egui::ProgressBar::new(p.allocated as f32 / p.size.max(1) as f32).text(format!(
                    "{} of {} used",
                    human(p.allocated),
                    human(p.size)
                )),
            );
            let mut notes = sharing_notes(p, human);
            if p.dedupratio > 1.0 {
                notes.insert(0, format!("dedup {:.2}x", p.dedupratio));
            }
            for n in notes {
                ui.label(RichText::new(n).small());
            }
            ui.add_space(4.0);
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.heading("Datasets");
            if ui.button(format!("sort: {}", self.sort.label())).clicked() {
                self.sort = self.sort.next();
            }
        });
        let mut list: Vec<Dataset> = match self.focus.as_ref().and_then(|f| self.find(f)) {
            Some(f) => f.children.clone(),
            None => self.roots().to_vec(),
        };
        let mut refs: Vec<&Dataset> = list.iter().collect();
        self.sort.sort(&mut refs);
        let order: Vec<String> = refs.iter().map(|d| d.name.clone()).collect();
        list.sort_by_key(|d| order.iter().position(|n| *n == d.name));
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("children").striped(true).num_columns(3).show(ui, |ui| {
                for d in &list {
                    let sel = self.selected.as_deref() == Some(d.name.as_str());
                    let label = format!(
                        "{}{}{}",
                        d.short_name(),
                        if d.children.is_empty() { "" } else { "/" },
                        if d.kind == Kind::Volume { " [vol]" } else { "" }
                    );
                    let r = ui.selectable_label(sel, label);
                    if r.clicked() {
                        self.select(Some(d.name.clone()));
                    }
                    if r.double_clicked() && !d.children.is_empty() {
                        self.focus = Some(d.name.clone());
                    }
                    ui.label(human(d.props.used));
                    ui.label(RichText::new(format!("snap {}", human(d.props.usedbysnapshots))).weak());
                    ui.end_row();
                }
            });
        });
    }

    fn treemap(&mut self, ui: &mut egui::Ui) {
        let tiles = self.tiles();
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let painter = ui.painter_at(rect);
        if tiles.is_empty() {
            let msg = if self.loading[self.host].is_some() {
                "loading… (minutes on a busy host with many snapshots)"
            } else {
                "nothing to show"
            };
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                msg,
                FontId::proportional(16.0),
                ui.visuals().weak_text_color(),
            );
            return;
        }
        let values: Vec<f64> = tiles.iter().map(|t| t.bytes as f64).collect();
        let rects = treemap::squarify(&values, rect.shrink(2.0));
        let text_color = Color32::WHITE;
        for (i, (tile, r)) in tiles.iter().zip(rects).enumerate() {
            if !r.is_positive() {
                continue;
            }
            let r = r.shrink(1.0);
            let resp = ui.interact(r, Id::unique(("tile", i, &tile.dataset)), Sense::click());
            // Category stripes from left to right, proportional to their share.
            let total = tile.breakdown.total().max(1) as f32;
            let mut x = r.min.x;
            for c in Category::ALL {
                let w = tile.breakdown.get(c) as f32 / total * r.width();
                if w > 0.0 {
                    painter.rect_filled(
                        Rect::from_min_max(pos2(x, r.min.y), pos2(x + w, r.max.y)),
                        0.0,
                        color(c),
                    );
                    x += w;
                }
            }
            let selected = self.selected.as_deref() == Some(tile.dataset.as_str()) && !tile.label.starts_with('(');
            let stroke = if selected {
                Stroke::new(3.0, Color32::YELLOW)
            } else if resp.hovered() {
                Stroke::new(2.0, Color32::WHITE)
            } else {
                Stroke::new(1.0, Color32::from_black_alpha(160))
            };
            painter.rect_stroke(r, 2.0, stroke, StrokeKind::Inside);
            if r.width() > 50.0 && r.height() > 30.0 {
                let font = FontId::proportional(13.0);
                let name = if tile.drillable {
                    format!("{}/", tile.label)
                } else {
                    tile.label.clone()
                };
                painter.text(r.min + vec2(5.0, 4.0), Align2::LEFT_TOP, name, font.clone(), text_color);
                painter.text(
                    r.min + vec2(5.0, 20.0),
                    Align2::LEFT_TOP,
                    human(tile.bytes),
                    font,
                    text_color,
                );
            }
            let b = tile.breakdown;
            let resp = resp.on_hover_ui(|ui| {
                ui.strong(&tile.dataset);
                for c in Category::ALL {
                    if b.get(c) > 0 {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("■").color(color(c)));
                            ui.label(format!("{}: {}", c.label(), human(b.get(c))));
                        });
                    }
                }
                if tile.drillable {
                    ui.weak("double-click to open");
                }
            });
            if resp.clicked() {
                self.select(Some(tile.dataset.clone()));
            }
            if resp.double_clicked() && tile.drillable {
                self.focus = Some(tile.dataset.clone());
            }
        }
    }

    fn bottom_panel(&mut self, ui: &mut egui::Ui) {
        let Some(d) = self.selected.as_ref().and_then(|s| self.find(s)).cloned() else {
            ui.centered_and_justified(|ui| ui.weak("Select a dataset (click a tile; double-click to open it)"));
            return;
        };
        // Pool-level findings belong to the pool's root dataset only.
        let pools: Vec<Pool> = self.data[self.host]
            .as_ref()
            .map(|h| h.pools.iter().filter(|p| p.name == d.name).cloned().collect())
            .unwrap_or_default();
        let found = zspace_core::findings(&pools, std::slice::from_ref(&d));
        ui.horizontal(|ui| {
            ui.heading(&d.name);
            ui.selectable_value(&mut self.tab, Tab::Details, "Details");
            ui.selectable_value(
                &mut self.tab,
                Tab::Snapshots,
                format!("Snapshots ({})", d.snapshots.len()),
            );
            ui.selectable_value(
                &mut self.tab,
                Tab::Why,
                format!("Where did the space go ({})", found.len()),
            );
        });
        ui.separator();
        match self.tab {
            Tab::Details => self.details(ui, &d),
            Tab::Snapshots => self.snapshots(ui, &d),
            Tab::Why => Self::why(ui, &found),
        }
    }

    /// Everything in this dataset and below that takes or pins space without being plain data.
    fn why(ui: &mut egui::Ui, found: &[Finding]) {
        if found.is_empty() {
            ui.weak("Nothing unusual: all space here is plain data.");
            return;
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("why").num_columns(3).striped(true).show(ui, |ui| {
                for x in found {
                    let size = if x.bytes == 0 { "-".to_string() } else { human(x.bytes) };
                    ui.label(RichText::new(size).strong());
                    ui.label(&x.subject);
                    ui.vertical(|ui| {
                        if x.level == Level::Warning {
                            ui.label(RichText::new(&x.message).color(Color32::RED));
                        } else {
                            ui.label(&x.message);
                        }
                        if let Some(h) = &x.hint {
                            ui.weak(format!("→ {h}"));
                        }
                    });
                    ui.end_row();
                }
            });
        });
    }

    fn details(&mut self, ui: &mut egui::Ui, d: &Dataset) {
        if self.limits_for.as_deref() != Some(d.name.as_str()) {
            let p = &d.props;
            let show = |v: u64| if v == 0 { "none".to_string() } else { human(v) };
            self.limits = [
                show(p.quota),
                show(p.refquota),
                show(p.reservation),
                show(p.refreservation),
            ];
            self.limits_for = Some(d.name.clone());
        }
        let b = Breakdown::of(d);
        let pool = self.data[self.host]
            .as_ref()
            .and_then(|h| pool_of(&h.pools, &d.name))
            .cloned();
        ui.columns(2, |cols| {
            let ui = &mut cols[0];
            egui::Grid::new("breakdown").num_columns(3).show(ui, |ui| {
                for c in Category::ALL {
                    ui.label(RichText::new("■").color(color(c)));
                    ui.label(c.label());
                    let pct = b.get(c) as f64 * 100.0 / d.props.used.max(1) as f64;
                    ui.label(format!("{:>9}  {pct:5.1}%", human(b.get(c))));
                    ui.end_row();
                }
                ui.label("");
                ui.strong("used");
                ui.strong(human(d.props.used));
                ui.end_row();
            });
            let p = &d.props;
            ui.add_space(6.0);
            ui.label(format!(
                "available {}   referenced {}   logical {}",
                human(p.available),
                human(p.referenced),
                human(p.logicalused)
            ));
            if let Some(v) = p.volsize {
                ui.label(format!("volume size {}", human(v)));
            }
            ui.label(compression_text(p))
                .on_hover_text("The ratio includes snapshots and descendants; \"own data\" is the current data alone.");
            ui.label(dedup_text(p, pool.as_ref())).on_hover_text(
                "Deduplication is set per dataset, but ZFS measures its effect only for the whole pool.",
            );
            if let Some(origin) = &p.origin {
                ui.label(RichText::new(format!("clone of {origin}")).color(Color32::YELLOW));
            }
            if !d.children.is_empty() {
                let r = Breakdown::recursive(d);
                ui.label(format!(
                    "incl. descendants: data {}, snapshots {}, refreserv {}",
                    human(r.real),
                    human(r.snapshots()),
                    human(r.reserved)
                ));
            }

            let ui = &mut cols[1];
            ui.strong("Limits");
            let mut ops = Vec::new();
            egui::Grid::new("limits").num_columns(3).show(ui, |ui| {
                for (i, prop) in LimitProp::ALL.iter().enumerate() {
                    ui.label(prop.name());
                    ui.add(egui::TextEdit::singleline(&mut self.limits[i]).desired_width(110.0));
                    if ui.button("Set…").clicked() {
                        ops.push(Op::SetProp {
                            dataset: d.name.clone(),
                            prop: *prop,
                            value: self.limits[i].trim().to_string(),
                        });
                    }
                    ui.end_row();
                }
            });
            ui.add_space(8.0);
            if d.name.contains('/')
                && ui
                    .button(RichText::new("Destroy dataset…").color(Color32::RED))
                    .clicked()
            {
                ops.push(Op::DatasetDestroy {
                    dataset: d.name.clone(),
                    recursive: !d.children.is_empty(),
                });
            }
            if !ops.is_empty() {
                self.preview(ops);
            }
        });
    }

    fn snapshots(&mut self, ui: &mut egui::Ui, d: &Dataset) {
        let b = Breakdown::of(d);
        ui.horizontal(|ui| {
            ui.label(format!("{} in snapshots:", human(b.snapshots())));
            ui.label(RichText::new(format!("{} unique", human(b.snap_unique))).color(color(Category::SnapUnique)));
            ui.label(RichText::new(format!("{} shared", human(b.snap_shared))).color(color(Category::SnapShared)));
            ui.separator();
            if self.new_snap.is_empty() {
                self.new_snap = format!("zspace-{}", utc_stamp(now()));
            }
            ui.add(egui::TextEdit::singleline(&mut self.new_snap).desired_width(180.0));
            ui.checkbox(&mut self.recursive_snap, "recursive");
            if ui.button("Create snapshot…").clicked() {
                let op = Op::SnapCreate {
                    dataset: d.name.clone(),
                    name: self.new_snap.trim().to_string(),
                    recursive: self.recursive_snap,
                };
                self.new_snap.clear();
                self.preview(vec![op]);
            }
        });
        if d.snapshots.is_empty() {
            ui.weak("No snapshots.");
            return;
        }
        self.timeline(ui, d);

        let mut changed = false;
        ui.horizontal(|ui| {
            if ui.button("Select all").clicked() {
                self.marked = d.snapshots.iter().map(|s| s.name.clone()).collect();
                changed = true;
            }
            if ui.button("Select none").clicked() {
                self.marked.clear();
                changed = true;
            }
            let text = match &self.reclaim {
                Reclaim::None => "select snapshots to see what deleting them frees".to_string(),
                Reclaim::Pending => "computing…".into(),
                Reclaim::Done(v) => format!("deleting the {} selected frees {}", self.marked.len(), human(*v)),
                Reclaim::Failed(e) => format!("cannot compute: {e}"),
            };
            ui.label(RichText::new(text).strong());
            if !self.marked.is_empty()
                && ui
                    .button(RichText::new("Destroy selected…").color(Color32::RED))
                    .clicked()
            {
                let snaps = d
                    .snapshots
                    .iter()
                    .filter(|s| self.marked.contains(&s.name))
                    .map(|s| s.name.clone())
                    .collect();
                self.preview(vec![Op::SnapDestroy {
                    dataset: d.name.clone(),
                    snaps: SnapSpec::List(snaps),
                    recursive: false,
                }]);
            }
        });
        let t = now();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("snaps").striped(true).num_columns(6).show(ui, |ui| {
                for h in ["", "snapshot", "age", "unique", "written", "referenced"] {
                    ui.strong(h);
                }
                ui.end_row();
                for s in d.snapshots.iter().rev() {
                    let mut on = self.marked.contains(&s.name);
                    if ui.checkbox(&mut on, "").changed() {
                        if on {
                            self.marked.insert(s.name.clone());
                        } else {
                            self.marked.remove(&s.name);
                        }
                        changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label(format!("@{}", s.name));
                        if s.props.userrefs > 0 {
                            ui.label(RichText::new("held").color(Color32::YELLOW))
                                .on_hover_text("Has a hold: zfs refuses to destroy it until `zfs release`.");
                        }
                        if !s.props.clones.is_empty() {
                            ui.label(RichText::new("has clone").color(Color32::YELLOW))
                                .on_hover_text(format!("Origin of {}", s.props.clones.join(", ")));
                        }
                    });
                    ui.label(age(s.props.creation, t));
                    ui.label(human(s.props.used));
                    ui.label(human(s.props.written));
                    ui.label(human(s.props.referenced));
                    ui.end_row();
                }
            });
        });
        if changed {
            self.refresh_reclaim(d);
        }
    }

    /// Bars per snapshot, oldest left: full height = written, darker part = unique.
    fn timeline(&mut self, ui: &mut egui::Ui, d: &Dataset) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 70.0), Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
        let max = d
            .snapshots
            .iter()
            .map(|s| s.props.written.max(s.props.used))
            .max()
            .unwrap_or(1)
            .max(1) as f32;
        let n = d.snapshots.len() as f32;
        let w = (rect.width() / n).max(1.0);
        for (i, s) in d.snapshots.iter().enumerate() {
            let x0 = rect.min.x + i as f32 * w;
            let bar = |v: u64| {
                Rect::from_min_max(
                    pos2(x0 + 0.5, rect.max.y - v as f32 / max * rect.height()),
                    pos2(x0 + w - 0.5, rect.max.y),
                )
            };
            let marked = self.marked.contains(&s.name);
            let written_color = if marked {
                Color32::from_rgb(120, 120, 140)
            } else {
                Color32::from_gray(90)
            };
            painter.rect_filled(bar(s.props.written), 0.0, written_color);
            painter.rect_filled(bar(s.props.used), 0.0, color(Category::SnapUnique));
            let r = Rect::from_min_max(pos2(x0, rect.min.y), pos2(x0 + w, rect.max.y));
            let resp = ui.interact(r, Id::unique(("snapbar", &s.name)), Sense::click());
            if marked {
                painter.rect_stroke(r, 0.0, Stroke::new(1.5, Color32::RED), StrokeKind::Inside);
            }
            let resp = resp.on_hover_text(format!(
                "@{}\nwritten {}\nunique {}\n(click to select)",
                s.name,
                human(s.props.written),
                human(s.props.used)
            ));
            if resp.clicked() {
                if !self.marked.remove(&s.name) {
                    self.marked.insert(s.name.clone());
                }
                self.refresh_reclaim(d);
            }
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("■").color(Color32::from_gray(90)));
            ui.small("written since previous snapshot");
            ui.label(RichText::new("■").color(color(Category::SnapUnique)));
            ui.small("unique to the snapshot");
        });
    }

    fn dialog(&mut self, ctx: &egui::Context) {
        let mut close = false;
        let mut apply = None;
        match &mut self.dialog {
            Dialog::None => {}
            Dialog::Busy {
                text, since, change, ..
            } => {
                let r = egui::Modal::new(Id::unique("busy")).show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(text.as_str());
                        ui.weak(waited(*since));
                    });
                    ui.button(if *change { "Continue in background" } else { "Cancel" })
                        .clicked()
                });
                close = r.inner;
            }
            Dialog::Error(msg) => {
                let r = egui::Modal::new(Id::unique("error")).show(ctx, |ui| {
                    ui.set_max_width(520.0);
                    ui.heading("Error");
                    ui.label(RichText::new(msg.as_str()).color(Color32::RED));
                    ui.button("OK").clicked()
                });
                close = r.inner || r.should_close();
            }
            Dialog::Confirm {
                host,
                ops,
                previews,
                danger,
                typed,
            } => {
                let r = egui::Modal::new(Id::unique("confirm")).show(ctx, |ui| {
                    ui.set_max_width(640.0);
                    ui.heading("Confirm change");
                    for p in previews.iter() {
                        ui.strong(&p.summary);
                        ui.monospace(format!("$ {}", p.command));
                        egui::ScrollArea::vertical()
                            .max_height(200.0)
                            .id_salt(&p.command)
                            .show(ui, |ui| {
                                for d in &p.destroys {
                                    ui.label(RichText::new(format!("will destroy {d}")).color(Color32::RED));
                                }
                            });
                        if let Some(r) = p.reclaim {
                            ui.label(RichText::new(format!("frees {}", human(r))).color(Color32::GREEN));
                        }
                        for b in &p.blockers {
                            ui.label(RichText::new(format!("zfs will refuse: {b}")).color(Color32::YELLOW));
                        }
                        ui.separator();
                    }
                    let name = ops[0].dataset().to_string();
                    let ok = match danger {
                        Danger::Normal => true,
                        Danger::High => {
                            ui.label(format!("Type {name} to confirm:"));
                            ui.text_edit_singleline(typed);
                            *typed == name
                        }
                    };
                    let mut result = None;
                    ui.horizontal(|ui| {
                        if ui.add_enabled(ok, egui::Button::new("Apply")).clicked() {
                            result = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            result = Some(false);
                        }
                    });
                    result
                });
                match r.inner {
                    Some(true) => apply = Some((*host, ops.clone())),
                    Some(false) => close = true,
                    None => close = r.should_close(),
                }
            }
        }
        if let Some((host, ops)) = apply {
            self.apply(host, ops);
        } else if close {
            self.dialog = Dialog::None;
        }
    }
}

impl eframe::App for GuiApp {
    fn logic(&mut self, _ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.rx.try_recv() {
            self.handle(msg);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::left("side")
            .default_size(300.0)
            .resizable(true)
            .show(ui, |ui| self.side_panel(ui));
        egui::Panel::bottom("bottom")
            .default_size(300.0)
            .resizable(true)
            .show(ui, |ui| self.bottom_panel(ui));
        egui::CentralPanel::default().show(ui, |ui| self.treemap(ui));
        let ctx = ui.ctx().clone();
        self.dialog(&ctx);
    }
}
