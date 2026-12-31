//! ncdu-style terminal UI for zspace.

mod app;
mod ui;

use std::sync::Arc;
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyEventKind};
use zspace_core::ZfsSource;

pub fn run(sources: Vec<Arc<ZfsSource>>) -> std::io::Result<()> {
    let mut terminal = ratatui::init();
    let mut app = app::App::new(sources);
    let result = (|| {
        while !app.quit {
            terminal.draw(|f| ui::draw(f, &mut app))?;
            if event::poll(Duration::from_millis(100))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                app.handle_key(key);
            }
            while let Ok(msg) = app.rx.try_recv() {
                app.handle_msg(msg);
            }
        }
        Ok(())
    })();
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use zspace_core::exec::MockExec;

    const FIX: &str = "../zspace-core/tests/fixtures";

    fn app() -> app::App {
        app_with(
            "synthetic_list.tsv",
            "tank\t107374182400\t24964497408\t82409684992\t3\t23\tONLINE\t-\t0\t0\t1.00\n",
        )
    }

    fn app_with(list: &str, pools: &str) -> app::App {
        let fixture = |f: &str| std::fs::read_to_string(format!("{FIX}/{f}")).unwrap();
        let mock = MockExec::new()
            .on(&["zfs", "version"], "zfs-2.1.5-1\n")
            .on(&["zpool", "list"], pools)
            .on(&["zfs", "list"], &fixture(list))
            .on(
                &["zfs", "holds"],
                "pond/home@autosnap_2026-01-01_daily\tkeep\tMon Dec 28 2026\n",
            )
            .on(
                &["zfs", "destroy", "-nvp"],
                "destroy\ttank/home@s1\nreclaim\t1610612736\n",
            );
        let mut app = app::App::new(vec![Arc::new(ZfsSource::new(Box::new(mock)))]);
        let msg = app.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        app.handle_msg(msg);
        app
    }

    fn screen(app: &mut app::App) -> String {
        let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
        t.draw(|f| ui::draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key(app: &mut app::App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn drill_down_mark_snapshots_and_preview_destroy() {
        let mut app = app();
        let s = screen(&mut app);
        assert!(s.contains("tank/"), "{s}");
        assert!(s.contains("23.2G"), "{s}");

        key(&mut app, KeyCode::Enter);
        let s = screen(&mut app);
        assert!(s.contains("home"), "{s}");
        assert!(s.contains("vol [vol]"), "{s}");
        assert!(
            s.contains("compression lz4   ratio 1.25x (own data 1.30x)   saves about 3.60G"),
            "{s}"
        );
        assert!(s.contains("dedup off   whole pool 1.00x   copies 1"), "{s}");

        // home is the largest child, so it is selected first under the default sort.
        key(&mut app, KeyCode::Char('s'));
        key(&mut app, KeyCode::Char(' '));
        key(&mut app, KeyCode::Char(' '));
        // Two reclaim requests were started; only the newer answer counts.
        for _ in 0..2 {
            let msg = app.rx.recv_timeout(Duration::from_secs(5)).unwrap();
            app.handle_msg(msg);
        }
        let s = screen(&mut app);
        assert!(s.contains("@s1") && s.contains("@s3"), "{s}");
        assert!(s.contains("2 marked"), "{s}");
        assert!(s.contains("frees 1.50G"), "{s}");
        assert!(s.contains("2.00G unique to one snapshot, 2.00G shared"), "{s}");

        key(&mut app, KeyCode::Char('d'));
        let msg = app.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        app.handle_msg(msg);
        let s = screen(&mut app);
        assert!(s.contains("zfs destroy tank/home@s1,s2"), "{s}");
        assert!(s.contains("y = apply"), "{s}");
        key(&mut app, KeyCode::Esc);
        println!("{}", screen(&mut app));
    }

    #[test]
    fn cancelled_preview_does_not_pop_up_later() {
        let mut app = app();
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('s'));
        key(&mut app, KeyCode::Char('d'));
        let s = screen(&mut app);
        assert!(
            s.contains("collecting preview from mock") && s.contains("Esc = cancel"),
            "{s}"
        );
        key(&mut app, KeyCode::Char('x'));
        assert!(screen(&mut app).contains("collecting preview"), "only Esc cancels");
        key(&mut app, KeyCode::Esc);
        let msg = app.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        app.handle_msg(msg);
        let s = screen(&mut app);
        assert!(!s.contains("y = apply") && !s.contains("collecting"), "{s}");
    }

    #[test]
    fn why_popup_blocked_snapshots_and_refused_destroy() {
        const G: u64 = 1 << 30;
        let pools = format!(
            "pond\t{}\t{}\t{}\t12\t85\tONLINE\t{}\t0\t0\t1.00\n",
            600 * G,
            510 * G,
            90 * G,
            5 * G
        );
        let mut app = app_with("findings_list.tsv", &pools);
        key(&mut app, KeyCode::Char('w'));
        let s = screen(&mut app);
        assert!(s.contains("where did the space go"), "{s}");
        assert!(s.contains("pool is 85% full"), "{s}");
        assert!(s.contains("83.0G is reserved for this volume"), "{s}");
        assert!(s.contains("checkpoint holds 5.00G"), "{s}");
        key(&mut app, KeyCode::Esc);

        // pond -> home is the second largest child after vm.
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Down);
        let s = screen(&mut app);
        assert!(s.contains("2 snapshot(s) cannot be destroyed"), "{s}");
        key(&mut app, KeyCode::Char('s'));
        let s = screen(&mut app);
        assert!(s.contains("_daily  held") && s.contains("_daily  has clone"), "{s}");

        // Destroying the held snapshot: the preview says zfs will refuse.
        key(&mut app, KeyCode::Char('d'));
        let msg = app.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        app.handle_msg(msg);
        let s = screen(&mut app);
        assert!(s.contains("zfs will refuse") && s.contains("held by keep"), "{s}");
    }
}
