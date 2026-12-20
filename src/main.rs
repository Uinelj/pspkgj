#![no_std]
#![no_main]

extern crate alloc;

mod app;
mod font;
mod http;
mod icons;
mod netconf;
mod osk;
mod sysio;
mod systemctrl;
mod ui;
mod worker;

psp::module!("pkgp", 1, 0);

fn psp_main() {
    psp::enable_home_button();
    app::run();
}
