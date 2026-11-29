//! System fonts appended after egui's bundled ones, so text in scripts and symbols those lack (CJK, Arabic,
//! Indic, box drawing, emoji, ...) renders instead of showing empty boxes.
use std::path::PathBuf;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};

/// Candidate fallback fonts, most useful first. Missing ones are skipped. `(file, collection index)`.
fn candidates() -> Vec<(PathBuf, u32)> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        let dir = PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into())).join("Fonts");
        for f in [
            "consola.ttf",  // Consolas: Latin/Greek/Cyrillic at monospace widths
            "seguisym.ttf", // Segoe UI Symbol: arrows, math, dingbats, braille, ...
            "segoeui.ttf",  // Segoe UI: Arabic, Hebrew, Thai, Armenian, Georgian, ...
            "seguiemj.ttf", // Segoe UI Emoji (outline glyphs; the terminal paints colour ones itself)
            "msgothic.ttc", // MS Gothic: Japanese + most CJK ideographs, fixed width
            "msyh.ttc",     // Microsoft YaHei: simplified Chinese
            "malgun.ttf",   // Malgun Gothic: Korean
            "Nirmala.ttc",  // Nirmala UI: Indic scripts (Windows 11)
            "Nirmala.ttf",  // (Windows 10)
            "ebrima.ttf",   // Ebrima: Ethiopic, N'Ko, Tifinagh, ...
            "LeelawUI.ttf", // Leelawadee UI: Thai, Lao, Khmer, Buginese
            "seguihis.ttf", // Segoe UI Historic
        ] {
            out.push((dir.join(f), 0));
        }
    }
    #[cfg(target_os = "macos")]
    for f in [
        "/System/Library/Fonts/Menlo.ttc",
        "/System/Library/Fonts/Apple Symbols.ttf",
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    ] {
        out.push((f.into(), 0));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    for f in [
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
    ] {
        out.push((f.into(), 0));
    }
    out
}

/// A font file's contents, kept for the whole run and shared by egui and the emoji painter. On Windows the
/// file is memory-mapped, so the (large) CJK and emoji fonts cost no private memory.
pub fn load(path: &std::path::Path) -> Option<&'static [u8]> {
    static LOADED: std::sync::Mutex<Vec<(PathBuf, Option<&'static [u8]>)>> = std::sync::Mutex::new(Vec::new());
    let mut loaded = LOADED.lock().ok()?;
    if let Some((_, d)) = loaded.iter().find(|(p, _)| p == path) {
        return *d;
    }
    let data = map(path).filter(|d| ttf_parser::fonts_in_collection(d).is_some() || ttf_parser::Face::parse(d, 0).is_ok());
    loaded.push((path.to_owned(), data));
    data
}

#[cfg(windows)]
fn map(path: &std::path::Path) -> Option<&'static [u8]> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, GetFileSizeEx, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, OPEN_EXISTING};
    use windows_sys::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: plain Win32 calls; the view is never unmapped, so the slice stays valid for 'static. Font files
    // are not rewritten while in use (Windows refuses to replace an installed font that is open).
    unsafe {
        let file = CreateFileW(wide.as_ptr(), GENERIC_READ, FILE_SHARE_READ, std::ptr::null(), OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut());
        if file == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut size = 0i64;
        let ok = GetFileSizeEx(file, &mut size) != 0 && size > 0;
        let mapping = if ok { CreateFileMappingW(file, std::ptr::null(), PAGE_READONLY, 0, 0, std::ptr::null()) } else { std::ptr::null_mut() };
        CloseHandle(file);
        if mapping.is_null() {
            return None;
        }
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0);
        CloseHandle(mapping);
        if view.Value.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(view.Value as *const u8, size as usize))
    }
}

#[cfg(not(windows))]
fn map(path: &std::path::Path) -> Option<&'static [u8]> {
    Some(Box::leak(std::fs::read(path).ok()?.into_boxed_slice()))
}

/// egui's default fonts followed by every system fallback found.
pub fn definitions() -> FontDefinitions {
    let mut defs = FontDefinitions::default();
    for (path, index) in candidates() {
        let Some(data) = load(&path) else { continue };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut fd = FontData::from_static(data);
        fd.index = index;
        defs.font_data.insert(name.clone(), fd);
        for family in [FontFamily::Monospace, FontFamily::Proportional] {
            defs.families.entry(family).or_default().push(name.clone());
        }
    }
    defs
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions());
}

#[cfg(test)]
mod tests {
    #[test]
    fn system_fallbacks_cover_scripts() {
        let ctx = eframe::egui::Context::default();
        ctx.set_fonts(super::definitions());
        let _ = ctx.run(Default::default(), |_| {});
        let font = eframe::egui::FontId::monospace(14.0);
        #[cfg(windows)]
        for s in ["日本語", "中文简体", "한국어", "العربية", "עברית", "हिन्दी", "ไทย", "⠿⣿", "😀🚀"] {
            assert!(ctx.fonts(|f| f.has_glyphs(&font, s)), "{s} not covered");
        }
    }
}
