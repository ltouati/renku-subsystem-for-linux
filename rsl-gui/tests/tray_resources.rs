// SPDX-License-Identifier: MIT
//! Regression tests ensuring the Deskbar tray replicant (`rsl-tray`) and GUI bridge (`rsl-gui`)
//! always ship with their required RenkuOS `BEOS:APP_SIG` and HVIF `BEOS:ICON` resources.
//!
//! Without `BEOS:APP_SIG = "application/x-vnd.RSL-Tray"` embedded in `rsl-tray` (and reflected
//! in BFS attributes via `mimeset -f` when packaged on BFS), Deskbar's `instantiate_object`
//! fails with `couldn't get mime sig for /boot/system/data/rsl/rsl-tray` and the tray icon
//! disappears silently.

use std::fs;
use std::path::PathBuf;

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn test_rsl_tray_rdef_has_app_sig_and_hvif_icon() {
    let rdef = fs::read_to_string(crate_root().join("native/rsl_tray.rdef"))
        .expect("read native/rsl_tray.rdef");
    assert!(
        rdef.contains(r#"resource(1, "BEOS:APP_SIG") #'MIMS' "application/x-vnd.RSL-Tray";"#),
        "rsl_tray.rdef must declare BEOS:APP_SIG = application/x-vnd.RSL-Tray"
    );
    assert!(
        rdef.contains("resource vector_icon") && rdef.contains("6E636966"),
        "rsl_tray.rdef must embed an HVIF vector_icon starting with magic 'ncif' (6E636966)"
    );
}

#[test]
fn test_rsl_icon_rdef_has_app_sig_and_hvif_icon() {
    let rdef = fs::read_to_string(crate_root().join("native/rsl_icon.rdef"))
        .expect("read native/rsl_icon.rdef");
    assert!(
        rdef.contains(r#"resource(1, "BEOS:APP_SIG") #'MIMS' "application/x-vnd.RSL-GuiBridge";"#),
        "rsl_icon.rdef must declare BEOS:APP_SIG = application/x-vnd.RSL-GuiBridge"
    );
    assert!(
        rdef.contains("resource vector_icon") && rdef.contains("6E636966"),
        "rsl_icon.rdef must embed an HVIF vector_icon starting with magic 'ncif' (6E636966)"
    );
}

#[test]
fn test_be_shim_uses_kmsg_set_team_icon_stti_protocol() {
    let shim = fs::read_to_string(crate_root().join("native/be_shim.cpp"))
        .expect("read native/be_shim.cpp");
    assert!(
        shim.contains("kMsgSetTeamIcon = 'stti'"),
        "be_shim.cpp must use the DeskbarPrivate.h kMsgSetTeamIcon ('stti') signal"
    );
    assert!(
        shim.contains(r#"msg.AddString("name", desired_label.c_str())"#)
            && shim.contains(r#"msg.AddData("rgba", B_RAW_TYPE"#)
            && shim.contains(r#"msg.AddBool("clear", true)"#),
        "be_shim.cpp must populate team, name, width/height/rgba, and clear fields on 'stti'"
    );
    assert!(
        shim.contains("taskbar_deskbar_team_")
            && shim.contains("B_REQUEST_LAUNCHED")
            && shim.contains("B_MESSAGE_NOT_UNDERSTOOD"),
        "be_shim.cpp must track Deskbar team_id, ignore B_MESSAGE_NOT_UNDERSTOOD during startup, and re-sync 'stti' when Deskbar restarts"
    );
    assert!(
        shim.contains("FormatDeskbarTitle") && shim.contains("be_app_create_with_sig"),
        "be_shim.cpp must preserve full active tab/window titles and support per-app worker signatures"
    );
    assert!(
        !shim.contains("be:icon_rgba"),
        "be_shim.cpp must not use legacy B_SOME_APP_LAUNCHED be:icon_rgba spoofing"
    );
}

#[test]
fn test_rsl_tray_protocol_and_out_of_line_instantiate() {
    let proto = fs::read_to_string(crate_root().join("native/rsl_tray_protocol.h"))
        .expect("read native/rsl_tray_protocol.h");
    assert!(
        proto.contains(r#"kRslTraySignature = "application/x-vnd.RSL-Tray""#),
        "rsl_tray_protocol.h must match rsl_tray.rdef signature"
    );

    let cpp = fs::read_to_string(crate_root().join("native/rsl_tray.cpp"))
        .expect("read native/rsl_tray.cpp");
    assert!(
        cpp.contains("RslTrayView::Instantiate(BMessage*"),
        "RslTrayView::Instantiate(BMessage*) must be defined out-of-line so Deskbar can resolve it"
    );
}

#[test]
fn test_precompiled_rsrc_files_are_valid_haiku_containers() {
    for (file, sig) in [
        ("native/rsl_tray.rsrc", b"application/x-vnd.RSL-Tray".as_slice()),
        ("native/rsl_icon.rsrc", b"application/x-vnd.RSL-GuiBridge".as_slice()),
    ] {
        let bytes = fs::read(crate_root().join(file)).expect("read precompiled .rsrc");
        assert!(
            bytes.starts_with(b"RS\0\0") && bytes.len() > 64,
            "{file} must start with Haiku RS\\0\\0 resource magic"
        );
        assert!(
            contains_subslice(&bytes, b"BEOS:APP_SIG") && contains_subslice(&bytes, sig),
            "{file} must contain BEOS:APP_SIG"
        );
        assert!(
            contains_subslice(&bytes, b"BEOS:ICON") && contains_subslice(&bytes, b"ncif"),
            "{file} must contain HVIF BEOS:ICON"
        );
    }
}

#[test]
fn test_built_haiku_rsl_tray_embeds_beos_app_sig_and_icon() {
    let workspace_root = crate_root()
        .parent()
        .expect("rsl-gui has workspace parent")
        .to_path_buf();

    let require_built = std::env::var("RSL_REQUIRE_HAIKU_TRAY").ok().as_deref() == Some("1");
    let mut checked = 0usize;

    for profile in ["release", "debug"] {
        let tray_bin = workspace_root
            .join("target/x86_64-unknown-haiku")
            .join(profile)
            .join("rsl-tray");
        if !tray_bin.is_file() {
            continue;
        }
        checked += 1;
        let bytes = fs::read(&tray_bin).expect("read built rsl-tray binary");
        assert!(
            contains_subslice(&bytes, b"BEOS:APP_SIG"),
            "{} is missing embedded BEOS:APP_SIG resource (run xres with rsl_tray.rsrc)",
            tray_bin.display()
        );
        assert!(
            contains_subslice(&bytes, b"application/x-vnd.RSL-Tray"),
            "{} is missing application/x-vnd.RSL-Tray signature",
            tray_bin.display()
        );
        assert!(
            contains_subslice(&bytes, b"BEOS:ICON") && contains_subslice(&bytes, b"ncif"),
            "{} is missing embedded HVIF BEOS:ICON resource",
            tray_bin.display()
        );
    }

    if require_built {
        assert!(
            checked > 0,
            "RSL_REQUIRE_HAIKU_TRAY=1 set, but no target/x86_64-unknown-haiku/{{release,debug}}/rsl-tray binary was found"
        );
    }
}
