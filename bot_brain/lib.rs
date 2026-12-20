//! The server's bot brain (`src/engine/bot_brain.rs` and what it uses), as
//! a DLL: build it with `cargo build --release` here, and a server started
//! with `--bot-brain bot_brain/target/release/bot_brain.dll` swaps it in.

#![allow(dead_code, unused_imports)]

/// The level ids `walls` knows (the server's `msg` and `combat`).
mod msg {
    pub const LEVEL_SOCIAL: u64 = 0xd09a_fd15_b1c7_5c04;
    pub const LEVEL_ARENA: u64 = 0x576e_d3f8_428e_bc4b;
}
mod combat {
    pub const LEVEL_DYSON: u64 = 0x43e2_da79_1464_2604;
    pub const LEVEL_COMBUSTION: u64 = 0x4267_0f2b_ed45_703c;
    pub const LEVEL_FISSION: u64 = 0xdf5c_a7b7_dfa3_83d4;
    pub const LEVEL_GAUSS: u64 = 0x43e2_da7a_0c62_3a19;
}

#[path = "../src/engine/walls.rs"]
mod walls;
#[path = "../src/engine/disc_sim.rs"]
mod disc_sim;
#[path = "../src/engine/bot_model.rs"]
mod bot_model;
#[path = "../src/engine/bot_pose.rs"]
mod bot_pose;
#[path = "../src/engine/bot_nav.rs"]
mod bot_nav;
#[path = "../src/engine/bot_brain.rs"]
mod bot_brain;

/// The brain's entry points, for the server.
#[unsafe(no_mangle)]
pub extern "C" fn ers_bot_brain() -> bot_brain::Api {
    bot_brain::api()
}
