pub mod app;
pub mod services;
pub mod state;
mod tools;

#[allow(clippy::all, clippy::unwrap_used, clippy::todo)]
pub mod ui {
    slint::include_modules!();
}
