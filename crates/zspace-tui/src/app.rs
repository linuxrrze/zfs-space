//! TUI state and key handling. Slow work runs on threads and reports back as `Msg`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::TableState;
use zspace_core::analysis::{now, utc_stamp};
use zspace_core::{Danger, Dataset, Finding, LimitProp, Op, Pool, Preview, SnapSpec, SortKey, ZfsSource, model};

pub struct HostData {
    pub pools: Vec<Pool>,
    pub roots: Vec<Dataset>,
}

pub enum Msg {
    Loaded {
        host: usize,
        result: Result<HostData, String>,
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

pub enum InputAction {
    CreateSnap { dataset: String },
    SetProp { dataset: String, prop: LimitProp },
}

pub enum Modal {
    None,
    Help,
    Message(String),
    /// The "where did the space go" report for the current level.
    Why {
        scope: String,
        findings: Vec<Finding>,
    },
    /// Waiting for the answer of `task`. Esc abandons it: a late answer is ignored,
    /// except that of a change, which goes on and is reported when done.
    Busy {
        text: String,
        since: Instant,
        task: u64,
        change: bool,
    },
    Input {
        title: String,
        buffer: String,
        action: InputAction,
    },
    PropMenu {
        dataset: String,
        selected: usize,
    },
    Confirm {
        host: usize,
        ops: Vec<Op>,
        previews: Vec<Preview>,
        danger: Danger,
        typed: String,
    },
}

pub enum Reclaim {
    None,
    Pending,
    Done(u64),
    Failed(String),
}

pub struct SnapView {
    pub dataset: String,
    pub table: TableState,
    pub marked: BTreeSet<String>,
    pub reclaim: Reclaim,
    pub generation: u64,
}

pub struct App {
    pub sources: Vec<Arc<ZfsSource>>,
    pub host: usize,
    pub data: Vec<Option<HostData>>,
    /// Since when each host is being read.
    pub loading: Vec<Option<Instant>>,
    /// Dataset names from the top level down to the one whose children are listed.
    pub path: Vec<String>,
    pub table: TableState,
    pub sort: SortKey,
    pub snaps: Option<SnapView>,
    pub modal: Modal,
    pub status: String,
    pub quit: bool,
    task: u64,
    tx: Sender<Msg>,
    pub rx: Receiver<Msg>,
}

impl App {
    pub fn new(sources: Vec<Arc<ZfsSource>>) -> App {
        let (tx, rx) = channel();
        let n = sources.len();
        let mut app = App {
            sources,
            host: 0,
            data: (0..n).map(|_| None).collect(),
            loading: vec![None; n],
            path: Vec::new(),
            table: TableState::default().with_selected(Some(0)),
            sort: SortKey::Used,
            snaps: None,
            modal: Modal::None,
            status: String::new(),
            quit: false,
            task: 0,
            tx,
            rx,
        };
        for h in 0..n {
            app.load(h);
        }
        app
    }

    pub fn load(&mut self, host: usize) {
        self.loading[host] = Some(Instant::now());
        let src = self.sources[host].clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                Ok(HostData {
                    pools: src.pools()?,
                    roots: src.tree(None)?,
                })
            })()
            .map_err(|e: zspace_core::Error| e.to_string());
            let _ = tx.send(Msg::Loaded { host, result });
        });
    }

    /// Findings for the dataset whose children are listed, or for the whole host at the top.
    fn why(&self) -> Modal {
        match self.parent() {
            Some(p) => {
                // Pool-level findings belong to the pool's root dataset only.
                let pools: Vec<Pool> = self.pools().iter().filter(|x| x.name == p.name).cloned().collect();
                Modal::Why {
                    scope: p.name.clone(),
                    findings: zspace_core::findings(&pools, std::slice::from_ref(p)),
                }
            }
            None => Modal::Why {
                scope: self.sources[self.host].host(),
                findings: zspace_core::findings(self.pools(), self.roots()),
            },
        }
    }

    pub fn roots(&self) -> &[Dataset] {
        self.data[self.host].as_ref().map(|d| d.roots.as_slice()).unwrap_or(&[])
    }

    pub fn pools(&self) -> &[Pool] {
        self.data[self.host].as_ref().map(|d| d.pools.as_slice()).unwrap_or(&[])
    }

    pub fn find(&self, name: &str) -> Option<&Dataset> {
        model::find(self.roots(), name)
    }

    /// The dataset whose children are listed, `None` at the top level.
    pub fn parent(&self) -> Option<&Dataset> {
        self.path.last().and_then(|n| self.find(n))
    }

    pub fn entries(&self) -> Vec<&Dataset> {
        let mut v: Vec<&Dataset> = match self.parent() {
            Some(p) => p.children.iter().collect(),
            None => self.roots().iter().collect(),
        };
        self.sort.sort(&mut v);
        v
    }

    pub fn selected(&self) -> Option<&Dataset> {
        let e = self.entries();
        self.table.selected().and_then(|i| e.get(i).copied())
    }

    pub fn snap_dataset(&self) -> Option<&Dataset> {
        self.snaps.as_ref().and_then(|s| self.find(&s.dataset))
    }

    pub fn handle_msg(&mut self, msg: Msg) {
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
                        if host == self.host {
                            self.fix_path();
                        }
                    }
                    Err(e) => self.modal = Modal::Message(format!("{}: {e}", self.sources[host].host())),
                }
            }
            Msg::Reclaim { generation, result } => {
                if let Some(sv) = self.snaps.as_mut().filter(|s| s.generation == generation) {
                    sv.reclaim = match result {
                        Ok(b) => Reclaim::Done(b),
                        Err(e) => Reclaim::Failed(e),
                    };
                }
            }
            Msg::Previewed { task: id, .. } if !matches!(self.modal, Modal::Busy { task, .. } if task == id) => {}
            Msg::Previewed { host, ops, result, .. } => {
                self.modal = match result {
                    Ok(previews) => {
                        let danger = ops.iter().map(Op::danger).max().unwrap_or(Danger::Normal);
                        Modal::Confirm {
                            host,
                            ops,
                            previews,
                            danger,
                            typed: String::new(),
                        }
                    }
                    Err(e) => Modal::Message(e),
                };
            }
            Msg::Applied { host, result } => {
                match result {
                    Ok(s) => {
                        self.status = s;
                        // Unless it was hidden and something else is open by now.
                        if matches!(self.modal, Modal::Busy { change: true, .. }) {
                            self.modal = Modal::None;
                        }
                    }
                    Err(e) => self.modal = Modal::Message(e),
                }
                if let Some(sv) = self.snaps.as_mut() {
                    sv.marked.clear();
                    sv.reclaim = Reclaim::None;
                }
                self.load(host);
            }
        }
    }

    /// After a reload, drop path entries that no longer exist and keep the selection in range.
    fn fix_path(&mut self) {
        while let Some(last) = self.path.last() {
            if self.find(last).is_some() {
                break;
            }
            self.path.pop();
        }
        if self.snaps.as_ref().is_some_and(|s| self.find(&s.dataset).is_none()) {
            self.snaps = None;
        }
        let n = self.entries().len();
        let sel = self.table.selected().unwrap_or(0).min(n.saturating_sub(1));
        self.table.select(Some(sel));
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        match std::mem::replace(&mut self.modal, Modal::None) {
            Modal::None => {}
            busy @ Modal::Busy { .. } => {
                if key.code != KeyCode::Esc {
                    self.modal = busy;
                }
                return;
            }
            Modal::Help | Modal::Message(_) | Modal::Why { .. } => return,
            Modal::Input {
                title,
                mut buffer,
                action,
            } => {
                match key.code {
                    KeyCode::Esc => {}
                    KeyCode::Enter => self.submit_input(buffer, action),
                    KeyCode::Backspace => {
                        buffer.pop();
                        self.modal = Modal::Input { title, buffer, action };
                    }
                    KeyCode::Char(c) => {
                        buffer.push(c);
                        self.modal = Modal::Input { title, buffer, action };
                    }
                    _ => self.modal = Modal::Input { title, buffer, action },
                }
                return;
            }
            Modal::PropMenu { dataset, mut selected } => {
                match key.code {
                    KeyCode::Esc => {}
                    KeyCode::Up | KeyCode::Char('k') => {
                        selected = selected.saturating_sub(1);
                        self.modal = Modal::PropMenu { dataset, selected };
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        selected = (selected + 1).min(LimitProp::ALL.len() - 1);
                        self.modal = Modal::PropMenu { dataset, selected };
                    }
                    KeyCode::Enter => {
                        let prop = LimitProp::ALL[selected];
                        self.modal = Modal::Input {
                            title: format!("{} for {dataset} (e.g. 100G, none)", prop.name()),
                            buffer: String::new(),
                            action: InputAction::SetProp { dataset, prop },
                        };
                    }
                    _ => self.modal = Modal::PropMenu { dataset, selected },
                }
                return;
            }
            Modal::Confirm {
                host,
                ops,
                previews,
                danger,
                mut typed,
            } => {
                match (danger, key.code) {
                    (_, KeyCode::Esc) | (Danger::Normal, KeyCode::Char('n')) => self.status = "aborted".into(),
                    (Danger::Normal, KeyCode::Char('y')) => self.apply(host, ops),
                    (Danger::High, KeyCode::Enter) if typed == ops[0].dataset() => self.apply(host, ops),
                    (Danger::High, KeyCode::Backspace) => {
                        typed.pop();
                        self.modal = Modal::Confirm {
                            host,
                            ops,
                            previews,
                            danger,
                            typed,
                        };
                    }
                    (Danger::High, KeyCode::Char(c)) => {
                        typed.push(c);
                        self.modal = Modal::Confirm {
                            host,
                            ops,
                            previews,
                            danger,
                            typed,
                        };
                    }
                    _ => {
                        self.modal = Modal::Confirm {
                            host,
                            ops,
                            previews,
                            danger,
                            typed,
                        }
                    }
                }
                return;
            }
        }
        if self.snaps.is_some() {
            self.snap_key(key);
        } else {
            self.browse_key(key);
        }
    }

    fn common_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.modal = Modal::Help,
            KeyCode::Char('w') => self.modal = self.why(),
            KeyCode::F(5) | KeyCode::Char('R') if self.loading[self.host].is_some() => {
                self.status = "still loading; a busy host with many snapshots can take minutes".into();
            }
            KeyCode::F(5) | KeyCode::Char('R') => {
                self.load(self.host);
                self.status = "refreshing…".into();
            }
            KeyCode::Tab if self.sources.len() > 1 => {
                self.host = (self.host + 1) % self.sources.len();
                self.path.clear();
                self.snaps = None;
                self.table.select(Some(0));
            }
            _ => return false,
        }
        true
    }

    fn browse_key(&mut self, key: KeyEvent) {
        if self.common_key(key) {
            return;
        }
        let n = self.entries().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.table.select_previous(),
            KeyCode::Down | KeyCode::Char('j') => {
                if self.table.selected().is_some_and(|i| i + 1 < n) {
                    self.table.select_next();
                }
            }
            KeyCode::PageUp => self
                .table
                .select(Some(self.table.selected().unwrap_or(0).saturating_sub(10))),
            KeyCode::PageDown => self
                .table
                .select(Some((self.table.selected().unwrap_or(0) + 10).min(n.saturating_sub(1)))),
            KeyCode::Home | KeyCode::Char('g') => self.table.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') => self.table.select(Some(n.saturating_sub(1))),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(d) = self.selected() {
                    if d.children.is_empty() {
                        let name = d.name.clone();
                        self.open_snaps(name);
                    } else {
                        let name = d.name.clone();
                        self.path.push(name);
                        self.table.select(Some(0));
                    }
                }
            }
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => self.go_up(),
            KeyCode::Char('s') => {
                if let Some(name) = self.selected().map(|d| d.name.clone()) {
                    self.open_snaps(name);
                }
            }
            KeyCode::Char('o') => {
                self.sort = self.sort.next();
                self.table.select(Some(0));
            }
            KeyCode::Char('c') => {
                if let Some(name) = self.selected().map(|d| d.name.clone()) {
                    self.ask_snap_name(name);
                }
            }
            KeyCode::Char('p') => {
                if let Some(name) = self.selected().map(|d| d.name.clone()) {
                    self.modal = Modal::PropMenu {
                        dataset: name,
                        selected: 0,
                    };
                }
            }
            KeyCode::Char('D') => {
                if let Some(d) = self.selected() {
                    let op = Op::DatasetDestroy {
                        dataset: d.name.clone(),
                        recursive: !d.children.is_empty(),
                    };
                    self.preview(vec![op]);
                }
            }
            _ => {}
        }
    }

    fn go_up(&mut self) {
        if let Some(left) = self.path.pop() {
            let idx = self.entries().iter().position(|d| d.name == left).unwrap_or(0);
            self.table.select(Some(idx));
        }
    }

    fn open_snaps(&mut self, dataset: String) {
        self.snaps = Some(SnapView {
            dataset,
            table: TableState::default().with_selected(Some(0)),
            marked: BTreeSet::new(),
            reclaim: Reclaim::None,
            generation: 0,
        });
    }

    fn ask_snap_name(&mut self, dataset: String) {
        self.modal = Modal::Input {
            title: format!("New snapshot of {dataset}"),
            buffer: format!("zspace-{}", utc_stamp(now())),
            action: InputAction::CreateSnap { dataset },
        };
    }

    fn snap_key(&mut self, key: KeyEvent) {
        if self.common_key(key) {
            return;
        }
        let Some(ds) = self.snap_dataset() else {
            self.snaps = None;
            return;
        };
        let names: Vec<String> = ds.snapshots.iter().map(|s| s.name.clone()).collect();
        let dataset = ds.name.clone();
        let sv = self.snaps.as_mut().unwrap();
        let n = names.len();
        let mut marks_changed = false;
        match key.code {
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => self.snaps = None,
            KeyCode::Up | KeyCode::Char('k') => sv.table.select_previous(),
            KeyCode::Down | KeyCode::Char('j') => {
                if sv.table.selected().is_some_and(|i| i + 1 < n) {
                    sv.table.select_next();
                }
            }
            KeyCode::Home | KeyCode::Char('g') => sv.table.select(Some(0)),
            KeyCode::End | KeyCode::Char('G') => sv.table.select(Some(n.saturating_sub(1))),
            KeyCode::Char(' ') => {
                if let Some(name) = sv.table.selected().and_then(|i| names.get(i)) {
                    if !sv.marked.remove(name) {
                        sv.marked.insert(name.clone());
                    }
                    marks_changed = true;
                    if sv.table.selected().is_some_and(|i| i + 1 < n) {
                        sv.table.select_next();
                    }
                }
            }
            KeyCode::Char('a') => {
                sv.marked = names.iter().cloned().collect();
                marks_changed = true;
            }
            KeyCode::Char('x') => {
                sv.marked.clear();
                marks_changed = true;
            }
            KeyCode::Char('c') => self.ask_snap_name(dataset),
            KeyCode::Char('d') | KeyCode::Delete => {
                let chosen: Vec<String> = if sv.marked.is_empty() {
                    sv.table
                        .selected()
                        .and_then(|i| names.get(i))
                        .cloned()
                        .into_iter()
                        .collect()
                } else {
                    names.iter().filter(|n| sv.marked.contains(*n)).cloned().collect()
                };
                if !chosen.is_empty() {
                    let op = Op::SnapDestroy {
                        dataset,
                        snaps: SnapSpec::List(chosen),
                        recursive: false,
                    };
                    self.preview(vec![op]);
                }
            }
            _ => {}
        }
        if marks_changed {
            self.refresh_reclaim(&names);
        }
    }

    /// Ask zfs how much the marked snapshots free together; stale answers are ignored.
    fn refresh_reclaim(&mut self, order: &[String]) {
        let host = self.host;
        let Some(sv) = self.snaps.as_mut() else { return };
        sv.generation += 1;
        if sv.marked.is_empty() {
            sv.reclaim = Reclaim::None;
            return;
        }
        sv.reclaim = Reclaim::Pending;
        let spec = SnapSpec::List(order.iter().filter(|n| sv.marked.contains(*n)).cloned().collect());
        let (dataset, generation) = (sv.dataset.clone(), sv.generation);
        let src = self.sources[host].clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = src.reclaim(&dataset, &spec).map_err(|e| e.to_string());
            let _ = tx.send(Msg::Reclaim { generation, result });
        });
    }

    fn submit_input(&mut self, buffer: String, action: InputAction) {
        let value = buffer.trim().to_string();
        let op = match action {
            InputAction::CreateSnap { dataset } => Op::SnapCreate {
                dataset,
                name: value,
                recursive: false,
            },
            InputAction::SetProp { dataset, prop } => Op::SetProp { dataset, prop, value },
        };
        if let Err(e) = op.validate() {
            self.modal = Modal::Message(e.to_string());
            return;
        }
        self.preview(vec![op]);
    }

    /// Show the waiting popup and return the number its answer has to carry.
    fn busy(&mut self, text: String, change: bool) -> u64 {
        self.task += 1;
        self.modal = Modal::Busy {
            text,
            since: Instant::now(),
            task: self.task,
            change,
        };
        self.task
    }

    fn preview(&mut self, ops: Vec<Op>) {
        let host = self.host;
        let task = self.busy(format!("collecting preview from {}…", self.sources[host].host()), false);
        let src = self.sources[host].clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = ops
                .iter()
                .map(|o| o.preview(&src))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string());
            let _ = tx.send(Msg::Previewed {
                task,
                host,
                ops,
                result,
            });
        });
    }

    fn apply(&mut self, host: usize, ops: Vec<Op>) {
        self.busy(format!("applying on {}…", self.sources[host].host()), true);
        let src = self.sources[host].clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = ops
                .iter()
                .try_for_each(|o| o.apply(&src))
                .map(|_| format!("done: {}", ops.iter().map(Op::summary).collect::<Vec<_>>().join("; ")))
                .map_err(|e| e.to_string());
            let _ = tx.send(Msg::Applied { host, result });
        });
    }
}
