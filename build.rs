use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/comic_converter.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    // Generate a standard Windows .res file from the ICO. MSVC links this
    // directly; MinGW needs it converted to a COFF object by windres.
    let ico = include_bytes!("assets/comic_converter.ico");
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    let mut res = Vec::new();
    resource(&mut res, 0, 0, 0, &[]);
    let mut group = ico[..6].to_vec();
    for i in 0..count {
        let start = 6 + usize::from(i) * 16;
        let entry = &ico[start..start + 16];
        let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        let id = i + 1;
        resource(&mut res, 3, id, 0x1030, &ico[offset..offset + size]);
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    resource(&mut res, 14, 1, 0x1030, &group);

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let res_path = out.join("comic_converter.res");
    fs::write(&res_path, res).expect("could not write Windows icon resource");

    let link_path = if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
        let obj_path = out.join("comic_converter_icon.o");
        let status = Command::new("windres")
            .args(["-J", "res", "-O", "coff", "-i"])
            .arg(&res_path)
            .arg("-o")
            .arg(&obj_path)
            .status()
            .expect("windres is required for Windows GNU builds (put MinGW bin on PATH)");
        assert!(
            status.success(),
            "windres failed to compile the application icon"
        );
        obj_path
    } else {
        res_path
    };
    println!(
        "cargo:rustc-link-arg-bin=comic_converter={}",
        link_path.display()
    );
}

// Binary resource header: ordinal type/name, neutral language, and DWORD
// alignment for each resource. Type 3 = RT_ICON; type 14 = RT_GROUP_ICON.
fn resource(out: &mut Vec<u8>, kind: u16, id: u16, flags: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    for word in [0xffff, kind, 0xffff, id] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}
