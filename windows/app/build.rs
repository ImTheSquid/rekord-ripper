use std::env;
use std::fs;
use std::path::PathBuf;

use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::core::PCSTR;

fn compile_shader(source: &[u8], entry: &str, target: &str, out_name: &str) {
    let entry_c = std::ffi::CString::new(entry).unwrap();
    let target_c = std::ffi::CString::new(target).unwrap();
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;

    let hr = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR(c"shader.hlsl".as_ptr().cast()),
            None,
            None,
            PCSTR(entry_c.as_ptr().cast()),
            PCSTR(target_c.as_ptr().cast()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = hr {
        let msg = errors
            .map(|b| unsafe {
                let slice = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(slice).into_owned()
            })
            .unwrap_or_default();
        panic!("HLSL compilation failed for {entry} ({target}): {err}\n{msg}");
    }
    let blob = code.expect("D3DCompile succeeded with null bytecode blob");
    let bytes = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    };
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out_dir.join(out_name), bytes).expect("write compiled DXBC shader");
}

fn main() {
    println!("cargo:rerun-if-changed=src/waveform/shader.hlsl");
    println!("cargo:rerun-if-changed=resources/AppIcon.ico");

    // Stage private self-contained Windows App Runtime files alongside the .exe.
    windows_reactor_setup::as_self_contained();

    // Compile the unified 3-band Rekordbox waveform HLSL shader into DXBC at build time.
    let hlsl = fs::read("src/waveform/shader.hlsl").expect("read src/waveform/shader.hlsl");
    compile_shader(&hlsl, "waveformVertex", "vs_5_0", "waveform_vs.dxbc");
    compile_shader(&hlsl, "waveformFragment", "ps_5_0", "waveform_ps.dxbc");

    // Embed Windows app icon + metadata when present.
    let mut res = winresource::WindowsResource::new();
    if PathBuf::from("resources/AppIcon.ico").is_file() {
        res.set_icon("resources/AppIcon.ico");
    }
    res.set("ProductName", "Rekord Ripper");
    res.set("FileDescription", "Rekordbox library preparation suite");
    res.set("CompanyName", "Alluja LLC");
    let _ = res.compile();
}
