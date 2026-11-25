//! Minimal read-only SQLite access through the OS-provided library, loaded at runtime
//! (`winsqlite3.dll` ships with Windows 10+; `libsqlite3` elsewhere). No C build, no link-time dependency;
//! if the library is missing the caller simply gets `None`.

use libloading::{Library, Symbol};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::sync::OnceLock;

type Db = c_void;
type Stmt = c_void;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 0x1;
const SQLITE_TRANSIENT: isize = -1;

fn lib() -> Option<&'static Library> {
    static LIB: OnceLock<Option<Library>> = OnceLock::new();
    LIB.get_or_init(|| {
        let names: &[&str] = if cfg!(windows) {
            &["winsqlite3.dll", "sqlite3.dll"]
        } else if cfg!(target_os = "macos") {
            &["libsqlite3.dylib"]
        } else {
            &["libsqlite3.so.0", "libsqlite3.so"]
        };
        names.iter().find_map(|n| unsafe { Library::new(n) }.ok())
    })
    .as_ref()
}

/// Run `sql` with one text parameter and return the first row's `ncols` columns as optional strings.
pub fn query_row(db_path: &Path, sql: &str, param: &str, ncols: c_int) -> Option<Vec<Option<String>>> {
    let lib = lib()?;
    let path = CString::new(db_path.to_str()?).ok()?;
    let sql = CString::new(sql).ok()?;
    let param = CString::new(param).ok()?;
    unsafe {
        let open: Symbol<unsafe extern "C" fn(*const c_char, *mut *mut Db, c_int, *const c_char) -> c_int> =
            lib.get(b"sqlite3_open_v2\0").ok()?;
        let close: Symbol<unsafe extern "C" fn(*mut Db) -> c_int> = lib.get(b"sqlite3_close\0").ok()?;
        let busy: Symbol<unsafe extern "C" fn(*mut Db, c_int) -> c_int> = lib.get(b"sqlite3_busy_timeout\0").ok()?;
        let prepare: Symbol<unsafe extern "C" fn(*mut Db, *const c_char, c_int, *mut *mut Stmt, *mut *const c_char) -> c_int> =
            lib.get(b"sqlite3_prepare_v2\0").ok()?;
        let bind: Symbol<unsafe extern "C" fn(*mut Stmt, c_int, *const c_char, c_int, isize) -> c_int> =
            lib.get(b"sqlite3_bind_text\0").ok()?;
        let step: Symbol<unsafe extern "C" fn(*mut Stmt) -> c_int> = lib.get(b"sqlite3_step\0").ok()?;
        let col: Symbol<unsafe extern "C" fn(*mut Stmt, c_int) -> *const c_char> = lib.get(b"sqlite3_column_text\0").ok()?;
        let finalize: Symbol<unsafe extern "C" fn(*mut Stmt) -> c_int> = lib.get(b"sqlite3_finalize\0").ok()?;

        let mut db = std::ptr::null_mut();
        if open(path.as_ptr(), &mut db, SQLITE_OPEN_READONLY, std::ptr::null()) != SQLITE_OK {
            close(db);
            return None;
        }
        busy(db, 2000);
        let mut stmt = std::ptr::null_mut();
        let mut out = None;
        if prepare(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) == SQLITE_OK
            && bind(stmt, 1, param.as_ptr(), -1, SQLITE_TRANSIENT) == SQLITE_OK
            && step(stmt) == SQLITE_ROW
        {
            out = Some(
                (0..ncols)
                    .map(|i| {
                        let p = col(stmt, i);
                        (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
                    })
                    .collect(),
            );
        }
        finalize(stmt);
        close(db);
        out
    }
}
