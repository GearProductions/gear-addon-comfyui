use gear_addon_live::{
    egui,
    host::{AppInfo, Session},
    view037::PanelView,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[test]
fn panel_draws_without_asking_the_host_to_do_anything() {
    let session = Session::new(
        Path::new(env!("CARGO_BIN_EXE_gear-addon-comfyui")),
        AppInfo {
            id: "test".into(),
            version: "1".into(),
            language: "en".into(),
        },
    );
    let ctx = egui::Context::default();
    let mut panel = PanelView::new(session.clone(), "server");
    let start = Instant::now();
    loop {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600., 760.))),
            max_texture_side: Some(8192),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| panel.show(ui, &|t| t.into()));
        output.textures_delta.clear();
        let vertices: usize = ctx
            .tessellate(output.shapes, 1.)
            .iter()
            .map(|s| match &s.primitive {
                egui::epaint::Primitive::Mesh(m) => m.vertices.len(),
                _ => 0,
            })
            .sum();
        if vertices > 1000 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "No panel returned");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(session.take_calls().is_empty());
}
