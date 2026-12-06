//! The mod platform pieces this DLL hosts (D-09): the loader for `mods/*.dll` and
//! `scripts/*.asi`, the list of mods the Mods page shows, and the small C ABI a mod can export to
//! put its settings on that page. The page itself is `crate::mods_page`.

pub mod abi;
pub mod loader;
pub mod more_players;
pub mod registry;
pub mod settings;
