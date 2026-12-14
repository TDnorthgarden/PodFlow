use std::io::Result;
use std::path::PathBuf;
use ttrpc_codegen_prost::{Codegen, Customize};

fn main() -> Result<()> {
    // 编译 collector protobuf 文件
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/collector.proto"], &["proto"])?;

    // 编译 NRI protobuf 文件（containerd 官方协议）
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/nri.proto"], &["proto"])?;

    // containerd NRI v0.6.1 使用 ttrpc。生成文件放在独立目录，避免与 tonic 输出冲突。
    let nri_out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"))
        .join("nri_official");
    std::fs::create_dir_all(&nri_out)?;
    Codegen::new()
        .out_dir(nri_out)
        .input("proto/nri_official.proto")
        .include("proto")
        .prost()
        .customize(Customize {
            async_all: true,
            gen_mod: true,
            ..Default::default()
        })
        .run()?;

    // 告诉 cargo 当 proto 文件变化时重新运行
    println!("cargo:rerun-if-changed=proto/collector.proto");
    println!("cargo:rerun-if-changed=proto/nri.proto");
    println!("cargo:rerun-if-changed=proto/nri_official.proto");

    Ok(())
}
