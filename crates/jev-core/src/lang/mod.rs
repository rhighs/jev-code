pub mod c;
pub mod core;
pub mod go;
pub mod javascript;
pub mod lua;
pub mod ruby;
pub mod rust;
pub mod toolchain;

#[must_use]
pub fn bundled_dialects() -> Vec<core::Dialect> {
    vec![
        javascript::javascript_dialect(),
        javascript::typescript_dialect(),
        c::dialect(),
        rust::dialect(),
        go::dialect(),
        lua::dialect(),
        ruby::dialect(),
    ]
}
