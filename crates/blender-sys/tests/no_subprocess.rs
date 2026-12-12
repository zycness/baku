//! The library never starts a copy of its own executable. Blender's subprocess workers
//! (BlenderSubprocess: OpenGL's parallel shader compilation) run `/proc/self/exe`, which for the
//! library is the host (ba-daemon, a test binary), so each worker would be another host. Library
//! builds compile BLI_subprocess out (BLI_SUBPROCESS_SUPPORT 0 under WITH_BAKU_LIB), so no
//! code that could spawn one is linked in, whichever GPU backend the build enables. Checked on the
//! built library itself: its symbol table names no BlenderSubprocess and no compilation-subprocess
//! entry point. GPU-free; reads the file, loads nothing.

// MSVC keeps private symbols in a separate PDB, not in the DLL.
#![cfg(unix)]

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

#[test]
fn library_links_no_subprocess_spawning() {
    let path = blender_sys::loaded_lib_path();
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    // The check reads symbol names: the library must carry them, or absence would prove nothing.
    assert!(
        contains(&bytes, b"BKE_scene_graph_update_tagged"),
        "{} has no symbol names to check",
        path.display()
    );
    for symbol in ["BlenderSubprocess", "GPU_compilation_subprocess_run"] {
        assert!(
            !contains(&bytes, symbol.as_bytes()),
            "{} links {symbol}: it could start a copy of its host executable",
            path.display()
        );
    }
}
