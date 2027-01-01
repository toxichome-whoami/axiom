use rust_embed::Embed;

#[derive(Embed)]
#[folder = "../../ui/dist/"]
struct FrontendAssets;

/// C-ABI asset lookup exported by `axiom_frontend.dll` / `libaxiom_frontend.so`.
///
/// # Safety
///
/// - `path_ptr` must point to `path_len` valid UTF-8 bytes.
/// - `out_ptr` and `out_len` must be valid writable pointers.
/// - On hit, writes a pointer/length to static read-only bytes embedded in this library
///   (valid for the lifetime of the loaded library) and returns `1`. Returns `0` if not found
///   or `-1` on invalid arguments.
#[no_mangle]
pub unsafe extern "C" fn axiom_frontend_get_asset(
    path_ptr: *const u8,
    path_len: usize,
    out_ptr: *mut *const u8,
    out_len: *mut usize,
) -> i32 {
    if path_ptr.is_null() || out_ptr.is_null() || out_len.is_null() {
        return -1;
    }
    let slice = std::slice::from_raw_parts(path_ptr, path_len);
    let Ok(path) = std::str::from_utf8(slice) else {
        return -1;
    };

    if let Some(asset) = FrontendAssets::get(path) {
        if let std::borrow::Cow::Borrowed(bytes) = asset.data {
            *out_ptr = bytes.as_ptr();
            *out_len = bytes.len();
            return 1;
        }
    }
    0
}
