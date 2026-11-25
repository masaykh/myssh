//! egui's bundled fonts lack many symbols (they render as empty boxes); keep UI icons to covered ones.
use eframe::egui;

#[test]
fn ui_symbols_are_in_bundled_fonts() {
    let mut used = String::new();
    for f in ["src/main.rs", "src/files.rs"] {
        used += &std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(f)).unwrap();
    }
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |_| {});
    let font = egui::FontId::proportional(13.0);
    let mut missing: Vec<char> = used
        .chars()
        .filter(|c| (*c as u32) >= 0x2000 && !(0x2500..=0x257f).contains(&(*c as u32))) // box drawing = code comments
        .filter(|c| !ctx.fonts(|f| f.has_glyphs(&font, &c.to_string())))
        .collect();
    missing.sort();
    missing.dedup();
    assert!(missing.is_empty(), "symbols missing from egui fonts: {missing:?}");
}
