use super::{c, core::Dialect, go, javascript, lua, ruby, rust};

pub fn bundled_dialects() -> Vec<Dialect> {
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
