// Release channel of this build, shared by the client and installer build scripts.
//
// CI stamps nightly builds with `DOUBLESLASH_BUILD_ID=nightly-<sha>-<run>`. Those
// builds carry the blue icon, so a nightly launch is told apart from a stable one
// by its icon alone. Every other build carries the red icon.
//
// Include it inside a module (`mod channel { include!("../build_channel.rs"); }`)
// gated to the builds that embed an icon, so no other build sees unused items.

/// Path of the red stable icon, relative to a crate directory under `rust/`.
pub const STABLE_ICON: &str = "../../assets/doubleslash.ico";
/// Path of the blue nightly icon, relative to a crate directory under `rust/`.
pub const NIGHTLY_ICON: &str = "../../assets/doubleslash-nightly.ico";

/// The application icon for this build's channel.
pub fn channel_icon() -> &'static str {
    println!("cargo:rerun-if-env-changed=DOUBLESLASH_BUILD_ID");
    println!("cargo:rerun-if-changed={STABLE_ICON}");
    println!("cargo:rerun-if-changed={NIGHTLY_ICON}");
    let nightly = std::env::var("DOUBLESLASH_BUILD_ID")
        .is_ok_and(|id| id.trim().starts_with("nightly"));
    if nightly {
        NIGHTLY_ICON
    } else {
        STABLE_ICON
    }
}
