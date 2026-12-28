//! Generates `vmlinux.h` from the running kernel's BTF, compiles the BPF
//! scheduler against it and links the userspace binary with libbpf.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BPF_SRC: &str = "bpf/kernel_warp.bpf.c";
const DEFAULT_BTF: &str = "/sys/kernel/btf/vmlinux";

fn main() {
    println!("cargo:rerun-if-changed={BPF_SRC}");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=KERNEL_WARP_BTF");
    println!("cargo:rerun-if-env-changed=CLANG");
    println!("cargo:rerun-if-env-changed=BPFTOOL");

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set by cargo"));
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("CARGO_CFG_TARGET_ARCH not set");
    let bpf_arch = match arch.as_str() {
        "x86_64" => "x86",
        "aarch64" => "arm64",
        "riscv64" => "riscv",
        other => panic!("unsupported target architecture for BPF: {other}"),
    };

    let header = generate_vmlinux_h(&out);
    check_sched_ext_support(&header);

    let object = out.join("kernel_warp.bpf.o");
    let clang = env::var("CLANG").unwrap_or_else(|_| "clang".into());
    run(Command::new(clang)
        .args(["-O2", "-g", "-target", "bpf", "-Wall"])
        .arg("-Wno-missing-declarations")
        .arg(format!("-D__TARGET_ARCH_{bpf_arch}"))
        .arg("-I")
        .arg(&out)
        .args(["-I", "/usr/include", "-c", BPF_SRC, "-o"])
        .arg(&object));

    link_libbpf();
}

fn generate_vmlinux_h(out: &Path) -> String {
    let btf = env::var("KERNEL_WARP_BTF").unwrap_or_else(|_| DEFAULT_BTF.into());
    let bpftool = env::var("BPFTOOL").unwrap_or_else(|_| "bpftool".into());
    let output = Command::new(&bpftool)
        .args(["btf", "dump", "file", &btf, "format", "c"])
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {bpftool}: {e}"));
    assert!(
        output.status.success(),
        "bpftool could not dump {btf}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::write(out.join("vmlinux.h"), &output.stdout).expect("cannot write vmlinux.h");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Fail early with a readable message instead of a wall of clang errors.
fn check_sched_ext_support(header: &str) {
    let ops = header
        .split_once("\nstruct sched_ext_ops {")
        .and_then(|(_, rest)| rest.split_once("\n};"))
        .map(|(body, _)| body)
        .expect("kernel BTF has no struct sched_ext_ops: CONFIG_SCHED_CLASS_EXT is required");

    for member in [
        "select_cpu",
        "enqueue",
        "dispatch",
        "runnable",
        "running",
        "stopping",
        "init",
        "exit",
        "timeout_ms",
        "name",
    ] {
        let found = ops.contains(&format!("(*{member})")) || ops.contains(&format!(" {member}"));
        assert!(
            found,
            "struct sched_ext_ops lacks `{member}` on this kernel"
        );
    }

    for kfunc in [
        "scx_bpf_create_dsq",
        "scx_bpf_dsq_insert",
        "scx_bpf_dsq_insert_vtime",
        "scx_bpf_dsq_move_to_local",
        "scx_bpf_select_cpu_and",
        "scx_bpf_kick_cpu",
        "scx_bpf_task_set_slice",
        "scx_bpf_task_set_dsq_vtime",
    ] {
        assert!(
            header.contains(&format!(" {kfunc}(")),
            "kernel does not export kfunc `{kfunc}`; a newer sched_ext kernel is required"
        );
    }
}

fn link_libbpf() {
    let flags = Command::new("pkg-config")
        .args(["--libs", "libbpf"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());

    match flags {
        Some(flags) => {
            for flag in flags.split_whitespace() {
                if let Some(dir) = flag.strip_prefix("-L") {
                    println!("cargo:rustc-link-search=native={dir}");
                } else if let Some(lib) = flag.strip_prefix("-l") {
                    println!("cargo:rustc-link-lib={lib}");
                }
            }
        }
        None => println!("cargo:rustc-link-lib=bpf"),
    }
}

fn run(cmd: &mut Command) {
    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("failed to execute {cmd:?}: {e}"));
    assert!(status.success(), "command failed: {cmd:?}");
}
