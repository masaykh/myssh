//! egui's bundled fonts lack many symbols (they render as empty boxes); keep UI text to covered ones.
use eframe::egui;

#[test]
fn ui_symbols_are_in_bundled_fonts() {
    let files = ["src/main.rs", "src/files.rs", "src/profiles.rs", "src/picker.rs", "src/term.rs", "../session/src/lib.rs", "../session/src/forward.rs", "../session/src/files.rs", "../session/src/scp.rs"];
    let mut used = String::new();
    for f in files {
        let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(f)).unwrap();
        // Only code lines can reach the screen; comments may use any characters.
        for line in text.lines().filter(|l| !l.trim_start().starts_with("//")) {
            used += line.split(" // ").next().unwrap_or(line);
            used.push('\n');
        }
    }
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |_| {});
    let font = egui::FontId::proportional(13.0);
    let mut missing: Vec<char> = used
        .chars()
        .filter(|c| (*c as u32) >= 0x2000)
        .filter(|c| !ctx.fonts(|f| f.has_glyphs(&font, &c.to_string())))
        .collect();
    missing.sort();
    missing.dedup();
    assert!(missing.is_empty(), "symbols missing from egui fonts: {missing:?}");
}
