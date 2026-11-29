//! Scratch geometry probe for the Tools screen (P6-X68): where do the four
//! section cards land at 1024x700? Deleted before the final commit.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use i_slint_backend_testing::{init_no_event_loop, mock_elapsed_time};
use rl_gui::App;
use rl_gui::vm::{self, AppVm};
use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::LogicalSize;
use slint::WindowSize;

fn settle() {
    for _ in 0..10 {
        mock_elapsed_time(Duration::ZERO);
    }
}

#[test]
fn probe_tools_geometry_1024() {
    init_no_event_loop();
    let app = Rc::new(App::new().unwrap());
    app.show().unwrap();
    app.window().set_size(WindowSize::Logical(LogicalSize {
        width: 1024.0,
        height: 700.0,
    }));
    let vm = Rc::new(Mutex::new(AppVm::new(
        app.clone(),
        None,
        Duration::from_secs(3600),
        Screen::Tools,
    )));
    vm.lock().unwrap().start();
    vm::wire(&app, &vm);
    settle();

    let labels = [
        "Back up the wallet file (encrypted)",
        "Export transactions",
        "Smartnode collateral",
        "Dust",
        "Input consolidation",
        "Combine inputs smaller than",
    ];
    for l in labels {
        let h = i_slint_backend_testing::ElementHandle::find_by_accessible_label(&**app, l).next();
        match h {
            Some(e) => {
                let p = e.absolute_position();
                println!("PROBE label={l:?} pos=({:.0},{:.0})", p.x, p.y);
            }
            None => println!("PROBE label={l:?} MISSING"),
        }
    }
    for id in ["tools-flick", "tools-col", "backup-section", "export-section", "card"] {
        let h = i_slint_backend_testing::ElementHandle::find_by_element_id(&**app, id).next();
        match h {
            Some(e) => {
                let p = e.absolute_position();
                let s = e.size();
                println!("PROBE id={id:?} pos=({:.0},{:.0}) size=({:.0}x{:.0})", p.x, p.y, s.width, s.height);
            }
            None => println!("PROBE id={id:?} MISSING"),
        }
    }
}
