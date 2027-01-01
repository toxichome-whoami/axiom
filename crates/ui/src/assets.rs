/*
 * Web UI asset loader. Loads the `axiom_frontend` shared library at runtime and
 * falls back to `ui/dist` on disk for development and tests.
 * Owned by: crates/ui (assets)
 * Key deps: libloading
 */

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

type GetAssetFn = unsafe extern "C" fn(*const u8, usize, *mut *const u8, *mut usize) -> i32;

struct LoadedFrontendLib {
    _lib: libloading::Library,
    get_asset: GetAssetFn,
}

// Safety: `axiom_frontend_get_asset` reads only static read-only embedded bytes inside the loaded library.
unsafe impl Send for LoadedFrontendLib {}
unsafe impl Sync for LoadedFrontendLib {}

static FRONTEND_LIB: OnceLock<Option<LoadedFrontendLib>> = OnceLock::new();

pub(crate) struct Asset {
    pub data: Cow<'static, [u8]>,
}

fn platform_frontend_lib_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "axiom_frontend.dll"
    } else if cfg!(target_os = "macos") {
        "libaxiom_frontend.dylib"
    } else {
        "libaxiom_frontend.so"
    }
}

fn load_frontend_lib() -> Option<&'static LoadedFrontendLib> {
    FRONTEND_LIB
        .get_or_init(|| {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Ok(explicit) = std::env::var("AXIOM_FRONTEND_LIB") {
                let trimmed = explicit.trim();
                if !trimmed.is_empty() {
                    candidates.push(PathBuf::from(trimmed));
                }
            }
            let lib_name = platform_frontend_lib_name();
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    candidates.push(dir.join(lib_name));
                }
            }
            candidates.push(PathBuf::from(lib_name));

            for path in candidates {
                if !path.exists() {
                    continue;
                }
                unsafe {
                    if let Ok(lib) = libloading::Library::new(&path) {
                        if let Ok(sym) = lib.get::<GetAssetFn>(b"axiom_frontend_get_asset\0") {
                            let get_asset = *sym;
                            return Some(LoadedFrontendLib {
                                _lib: lib,
                                get_asset,
                            });
                        }
                    }
                }
            }
            None
        })
        .as_ref()
}

fn lib_asset(path: &str) -> Option<Asset> {
    let lib = load_frontend_lib()?;
    let mut ptr: *const u8 = std::ptr::null();
    let mut len: usize = 0;
    let rc = unsafe { (lib.get_asset)(path.as_ptr(), path.len(), &mut ptr, &mut len) };
    if rc == 1 && !ptr.is_null() {
        // The frontend library is kept in a static OnceLock for the process
        // lifetime and its embedded assets are read-only.
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        return Some(Asset {
            data: Cow::Borrowed(slice),
        });
    }
    None
}

fn disk_asset(path: &str) -> Option<Asset> {
    let rel = Path::new(path);
    if rel.components().any(|c| {
        matches!(
            c,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    }) {
        return None;
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(explicit) = std::env::var("AXIOM_UI_DIST") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("ui/dist"));
            candidates.push(dir.join("dist"));
        }
    }
    candidates.push(PathBuf::from("ui/dist"));
    candidates.push(PathBuf::from("../ui/dist"));
    candidates.push(PathBuf::from("../../ui/dist"));
    candidates.push(PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../ui/dist"
    )));

    for base in candidates {
        let Ok(base_canon) = std::fs::canonicalize(&base) else {
            continue;
        };
        let candidate = base_canon.join(rel);
        let Ok(cand_canon) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if cand_canon.starts_with(&base_canon) && cand_canon.is_file() {
            if let Ok(bytes) = std::fs::read(&cand_canon) {
                return Some(Asset {
                    data: Cow::Owned(bytes),
                });
            }
        }
    }
    None
}

pub(crate) fn get_asset(path: &str) -> Option<Asset> {
    lib_asset(path).or_else(|| disk_asset(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_index_html_exists() {
        let asset = get_asset("index.html");
        assert!(
            asset.is_some(),
            "Web UI index.html must be available from the frontend library or ui/dist"
        );
    }
}
