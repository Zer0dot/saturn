// FNV-1a of the client-relative path, also used by resolve-ui-panic.py.
pub fn key(relative: &str) -> u32 {
    relative.bytes().fold(2166136261, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16777619)
    })
}
