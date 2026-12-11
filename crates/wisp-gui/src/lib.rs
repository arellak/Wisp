pub mod app;
pub mod services;
pub mod state;

#[allow(clippy::all, clippy::unwrap_used, clippy::todo)]
pub mod ui {
    slint::include_modules!();
}
