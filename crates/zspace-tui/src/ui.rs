//! Drawing the TUI.

use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, Wrap};
use zspace_core::analysis::{age, bar_cells, compression_text, dedup_text, elapsed, human, now, sharing_notes};
use zspace_core::model::pool_of;
use zspace_core::{Breakdown, Category, Danger, Kind, Level, LimitProp};

use crate::app::{App, Modal, Reclaim};

const BAR: usize = 20;

fn color(c: Category) -> Color {
    let (r, g, b) = c.rgb();
    Color::Rgb(r, g, b)
}

fn bar(b: &Breakdown, scale: u64) -> Line<'static> {
    Line::from(
        bar_cells(b, scale, BAR)
            .into_iter()
            .map(|(c, n)| Span::styled("█".repeat(n), Style::new().fg(color(c))))
            .collect::<Vec<_>>(),
    )
}

fn legend() -> Line<'static> {
    let mut spans = Vec::new();
    for c in Category::ALL {
        spans.push(Span::styled("■ ", Style::new().fg(color(c))));
        spans.push(Span::raw(format!("{}  ", c.label())));
    }
    Line::from(spans)
}

fn limit(b: u64) -> String {
    if b == 0 { "-".into() } else { human(b) }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let [header, main, detail, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(5),
        Constraint::Length(if app.snaps.is_some() { 8 } else { 10 }),
        Constraint::Length(1),
    ])
    .areas(f.area());

    draw_header(f, app, header);
    if app.snaps.is_some() {
        draw_snaps(f, app, main);
        draw_snap_detail(f, app, detail);
    } else {
        draw_datasets(f, app, main);
        draw_detail(f, app, detail);
    }
    let keys = if app.snaps.is_some() {
        "space mark  a all  x clear  d destroy  c snapshot  ← back  ? help  q quit"
    } else {
        "↵ open  ← up  s snapshots  w why  c snapshot  p limits  D destroy  o sort  R refresh  ? help  q quit"
    };
    let foot = if app.status.is_empty() {
        keys.to_string()
    } else {
        format!("{}  │  {keys}", app.status)
    };
    f.render_widget(Paragraph::new(foot).style(Style::new().fg(Color::DarkGray)), footer);
    draw_modal(f, app);
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let src = &app.sources[app.host];
    let mut spans = vec![Span::styled(" zspace ", Style::new().bold().reversed()), Span::raw(" ")];
    if app.sources.len() > 1 {
        spans.push(Span::raw(format!(
            "host {} ({}/{}, Tab) │ ",
            src.host(),
            app.host + 1,
            app.sources.len()
        )));
    } else {
        spans.push(Span::raw(format!("{} │ ", src.host())));
    }
    let path = match &app.snaps {
        Some(sv) => format!("{}@", sv.dataset),
        None => app.path.last().cloned().unwrap_or_else(|| "all pools".into()),
    };
    spans.push(Span::styled(path, Style::new().bold()));
    spans.push(Span::raw(format!(" │ sort: {}", app.sort.label())));
    if let Some(since) = app.loading[app.host] {
        let text = format!("  loading… {}", elapsed(since.elapsed()));
        spans.push(Span::styled(text, Style::new().fg(Color::Yellow)));
    }
    let pools: Vec<String> = app
        .pools()
        .iter()
        .map(|p| format!("{} {}/{} {}%", p.name, human(p.allocated), human(p.size), p.capacity))
        .collect();
    let mut second = legend();
    second.spans.insert(0, Span::raw(format!(" {}   ", pools.join("  "))));
    f.render_widget(Paragraph::new(vec![Line::from(spans), second]), area);
}

fn draw_datasets(f: &mut Frame, app: &mut App, area: Rect) {
    let entries = app.entries();
    let scale = app
        .parent()
        .map(|p| p.props.used)
        .unwrap_or_else(|| entries.iter().map(|d| d.props.used).max().unwrap_or(0));
    let rows: Vec<Row> = entries
        .iter()
        .map(|d| {
            let b = Breakdown::of(d);
            let mut name = d.short_name().to_string();
            if app.parent().is_none() {
                name = d.name.clone();
            }
            if !d.children.is_empty() {
                name.push('/');
            }
            if d.kind == Kind::Volume {
                name.push_str(" [vol]");
            }
            Row::new(vec![
                Cell::from(name),
                Cell::from(human(d.props.used)),
                Cell::from(human(b.real)),
                Cell::from(human(b.snapshots())),
                Cell::from(human(b.children)),
                Cell::from(bar(&b, scale)),
                Cell::from(d.snapshots.len().to_string()),
            ])
        })
        .collect();
    let empty = rows.is_empty();
    let table = Table::new(
        rows,
        [
            Constraint::Min(20),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(BAR as u16),
            Constraint::Length(6),
        ],
    )
    .header(Row::new(["NAME", "USED", "DATA", "SNAP", "CHILD", "", "SNAPS"]).bold())
    .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
    .block(Block::bordered().title(if empty && app.loading[app.host].is_some() {
        " loading… (minutes on a busy host with many snapshots) "
    } else {
        " datasets "
    }));
    f.render_stateful_widget(table, area, &mut app.table);
}

fn breakdown_lines(b: &Breakdown, total: u64) -> Vec<Line<'static>> {
    Category::ALL
        .iter()
        .map(|c| {
            let v = b.get(*c);
            let pct = if total > 0 {
                v as f64 * 100.0 / total as f64
            } else {
                0.0
            };
            Line::from(vec![
                Span::styled("■ ", Style::new().fg(color(*c))),
                Span::raw(format!("{:<12} {:>8} {:>5.1}%", c.label(), human(v), pct)),
            ])
        })
        .collect()
}

fn draw_detail(f: &mut Frame, app: &App, area: Rect) {
    let Some(d) = app.selected() else {
        f.render_widget(Block::bordered(), area);
        return;
    };
    let block = Block::bordered().title(format!(" {} ", d.name));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [left, right] = Layout::horizontal([Constraint::Length(34), Constraint::Min(10)]).areas(inner);
    let b = Breakdown::of(d);
    f.render_widget(Paragraph::new(breakdown_lines(&b, d.props.used)), left);
    let p = &d.props;
    let pool = pool_of(app.pools(), &d.name);
    let mut dedup = dedup_text(p, pool);
    // Room for these is only on the pool's own dataset, where they belong.
    if let Some(pool) = pool.filter(|x| x.name == d.name) {
        for note in sharing_notes(pool, human) {
            dedup.push_str(&format!("   {note}"));
        }
    }
    let mut lines = vec![
        Line::from(format!(
            "used {}   avail {}   refer {}   logical {}",
            human(p.used),
            human(p.available),
            human(p.referenced),
            human(p.logicalused)
        )),
        Line::from(compression_text(p)),
        Line::from(dedup),
        Line::from(format!(
            "quota {}   refquota {}   reservation {}   refreservation {}",
            limit(p.quota),
            limit(p.refquota),
            limit(p.reservation),
            limit(p.refreservation)
        )),
        Line::from(format!(
            "{} snapshots, {} written since the last one{}",
            d.snapshots.len(),
            human(p.written),
            p.volsize
                .map_or(String::new(), |v| format!("   volume size {}", human(v)))
        )),
    ];
    if let Some(origin) = &p.origin {
        lines.push(Line::from(format!("clone of {origin}")).yellow());
    }
    let blocked = d.snapshots.iter().filter(|s| s.blocked()).count();
    if blocked > 0 {
        lines.push(Line::from(format!("{blocked} snapshot(s) cannot be destroyed (holds or clones)")).yellow());
    }
    if !d.children.is_empty() {
        let r = Breakdown::recursive(d);
        lines.push(Line::from(format!(
            "incl. descendants: data {}  snapshots {}  refreserv {}",
            human(r.real),
            human(r.snapshots()),
            human(r.reserved)
        )));
    }
    f.render_widget(Paragraph::new(lines), right);
}

fn draw_snaps(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(d) = app.snap_dataset().cloned() else { return };
    let t = now();
    let sv = app.snaps.as_mut().unwrap();
    let max = d.snapshots.iter().map(|s| s.props.written).max().unwrap_or(0);
    let rows: Vec<Row> = d
        .snapshots
        .iter()
        .map(|s| {
            let mark = if sv.marked.contains(&s.name) { "●" } else { " " };
            let w = if max > 0 {
                (s.props.written as f64 / max as f64 * BAR as f64).round() as usize
            } else {
                0
            };
            Row::new(vec![
                Cell::from(mark).fg(Color::Red),
                Cell::from(Line::from(vec![
                    Span::raw(format!("@{}", s.name)),
                    Span::styled(
                        match (s.props.userrefs > 0, !s.props.clones.is_empty()) {
                            (true, true) => "  held, has clone",
                            (true, false) => "  held",
                            (false, true) => "  has clone",
                            (false, false) => "",
                        },
                        Style::new().fg(Color::Yellow),
                    ),
                ])),
                Cell::from(age(s.props.creation, t)),
                Cell::from(human(s.props.used)),
                Cell::from(human(s.props.written)),
                Cell::from(human(s.props.referenced)),
                Cell::from(Span::styled(
                    "▆".repeat(w),
                    Style::new().fg(color(Category::SnapUnique)),
                )),
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(1),
            Constraint::Min(24),
            Constraint::Length(5),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(BAR as u16),
        ],
    )
    .header(Row::new(["", "SNAPSHOT", "AGE", "UNIQUE", "WRITTEN", "REFER", "WRITTEN"]).bold())
    .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
    .block(Block::bordered().title(format!(" snapshots of {} (oldest first) ", d.name)));
    f.render_stateful_widget(table, area, &mut sv.table);
}

fn draw_snap_detail(f: &mut Frame, app: &App, area: Rect) {
    let (Some(d), Some(sv)) = (app.snap_dataset(), app.snaps.as_ref()) else {
        return;
    };
    let b = Breakdown::of(d);
    let reclaim = match &sv.reclaim {
        Reclaim::None => "mark snapshots with space to see what deleting them frees".to_string(),
        Reclaim::Pending => "computing…".into(),
        Reclaim::Done(v) => format!("destroying the marked snapshots frees {}", human(*v)),
        Reclaim::Failed(e) => format!("cannot compute: {e}"),
    };
    let lines = vec![
        Line::from(format!(
            "{} in snapshots: {} unique to one snapshot, {} shared by several",
            human(b.snapshots()),
            human(b.snap_unique),
            human(b.snap_shared)
        )),
        Line::from(
            "UNIQUE = freed by deleting only that snapshot; shared blocks are freed only when every snapshot holding them is gone.",
        ),
        Line::from(""),
        Line::from(vec![
            Span::styled(format!("{} marked: ", sv.marked.len()), Style::new().bold()),
            Span::styled(reclaim, Style::new().fg(color(Category::SnapUnique))),
        ]),
    ];
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(Block::bordered().title(" space held by snapshots ")),
        area,
    );
}

fn popup(f: &mut Frame, title: &str, text: Text, width: u16, height: u16) {
    let [area] = Layout::horizontal([Constraint::Length(width)])
        .flex(Flex::Center)
        .areas(f.area());
    let [area] = Layout::vertical([Constraint::Length(height)])
        .flex(Flex::Center)
        .areas(area);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(format!(" {title} "))),
        area,
    );
}

fn draw_modal(f: &mut Frame, app: &App) {
    match &app.modal {
        Modal::None => {}
        Modal::Help => popup(f, "help", Text::from(HELP), 70, 26),
        Modal::Why { scope, findings } => {
            let area = f.area();
            let (width, height) = (area.width.saturating_sub(4).min(120), area.height.saturating_sub(2));
            let mut lines: Vec<Line> = Vec::new();
            if findings.is_empty() {
                lines.push(Line::from("Nothing unusual: all space is plain data."));
            }
            // Each finding takes up to three lines; show what fits.
            for x in findings.iter().take((height.saturating_sub(4) / 3).max(1) as usize) {
                let size = if x.bytes == 0 { "-".to_string() } else { human(x.bytes) };
                let head = Line::from(vec![
                    Span::styled(format!("{size:>7}  "), Style::new().bold()),
                    Span::styled(x.subject.clone(), Style::new().fg(Color::Cyan)),
                ]);
                lines.push(if x.level == Level::Warning { head.red() } else { head });
                lines.push(Line::from(format!("         {}", x.message)));
                if let Some(h) = &x.hint {
                    lines.push(Line::from(format!("         → {h}")).dark_gray());
                }
            }
            lines.push(Line::from(""));
            lines.push(Line::from("(any key closes; `zspace why` prints the full list)").dark_gray());
            popup(
                f,
                &format!("where did the space go: {scope}"),
                Text::from(lines),
                width,
                height,
            );
        }
        Modal::Message(m) => popup(f, "error", Text::from(format!("{m}\n\n(any key)")).red(), 70, 12),
        Modal::Busy {
            text, since, change, ..
        } => {
            let esc = if *change {
                "Esc = continue in background"
            } else {
                "Esc = cancel"
            };
            let lines = vec![
                Line::from(format!("{text} {}", elapsed(since.elapsed()))),
                Line::from(esc).dark_gray(),
            ];
            popup(f, "working", Text::from(lines), 60, 4)
        }
        Modal::Input { title, buffer, .. } => popup(
            f,
            title,
            Text::from(format!("{buffer}█\n\nEnter = preview, Esc = cancel")),
            70,
            5,
        ),
        Modal::PropMenu { dataset, selected } => {
            let lines: Vec<Line> = LimitProp::ALL
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let l = Line::from(format!("  {}", p.name()));
                    if i == *selected { l.reversed() } else { l }
                })
                .collect();
            popup(f, &format!("set a limit on {dataset}"), Text::from(lines), 50, 6);
        }
        Modal::Confirm {
            previews,
            danger,
            typed,
            ops,
            ..
        } => {
            let mut lines: Vec<Line> = Vec::new();
            for p in previews {
                lines.push(Line::from(p.summary.clone()).bold());
                lines.push(Line::from(format!("  $ {}", p.command)));
                for d in p.destroys.iter().take(12) {
                    lines.push(Line::from(format!("  will destroy {d}")).red());
                }
                if p.destroys.len() > 12 {
                    lines.push(Line::from(format!("  … and {} more", p.destroys.len() - 12)).red());
                }
                if let Some(r) = p.reclaim {
                    lines.push(Line::from(format!("  frees {}", human(r))).green());
                }
                for b in &p.blockers {
                    lines.push(Line::from(format!("  zfs will refuse: {b}")).yellow().bold());
                }
            }
            lines.push(Line::from(""));
            match danger {
                Danger::Normal => lines.push(Line::from("y = apply, n/Esc = cancel").bold()),
                Danger::High => {
                    lines.push(
                        Line::from(format!(
                            "Type {} and press Enter to confirm, Esc cancels:",
                            ops[0].dataset()
                        ))
                        .bold(),
                    );
                    lines.push(Line::from(format!("> {typed}█")));
                }
            }
            let h = (lines.len() as u16 + 2).min(f.area().height);
            popup(f, "confirm change", Text::from(lines), 80, h);
        }
    }
}

const HELP: &str = "\
Datasets
  ↑↓ / j k     move           ↵ → l   open child / snapshots
  ← h ⌫        up a level     s       snapshots of selection
  o            change sort    c       create snapshot
  p            set quota/reservation
  D            destroy dataset (preview, type name to confirm)
  R / F5       reload         Tab     next host
  w            where did the space go: reservations, holds, clones,
               snapshots, pool overhead for the current level
Snapshots
  space        mark/unmark    a / x   mark all / clear
  d / Del      destroy marked (or selected) after preview
  Esc ←        back
Colours
  data        live data of the dataset (usedbydataset)
  snap unique freed by deleting that single snapshot
  snap shared held by several snapshots together
  children    space used by child datasets
  refreserv   unused part of a refreservation

Every change shows the exact zfs command and a dry run first.
Changes are logged to ~/.local/state/zspace/audit.log.
(any key closes)";
