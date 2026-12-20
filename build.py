#!/usr/bin/env python3
"""Reproducibly build the existing PDF Reader with the pinned native PDF engine."""
import argparse
import json
import os
import shlex
import re
import tempfile
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
PINS = json.loads((ROOT / "dependency-pins.json").read_text())
TRIPLE = "aarch64-unknown-linux-musl"


def run(command, env=None):
    subprocess.run([str(part) for part in command], check=True, env=env, cwd=ROOT)


def check_source(path, expected):
    source = path.resolve(strict=True)
    sha = subprocess.check_output(["git", "-C", str(source), "rev-parse", "HEAD"], text=True).strip()
    if sha != expected:
        raise ValueError(f"Source checkout is not at the reviewed pin {expected}.")
    status = subprocess.check_output(["git", "-C", str(source), "status", "--porcelain", "--untracked-files=all"])
    if status:
        raise ValueError("Dependency source checkout has uncommitted or untracked content.")
    return source


def bind(name, source):
    link = ROOT / "deps" / name
    link.parent.mkdir(exist_ok=True)
    if link.is_symlink():
        if link.resolve() != source:
            raise ValueError(f"Remove the generated deps/{name} link before selecting another checkout.")
    elif link.exists():
        raise ValueError(f"deps/{name} must be a generated checkout link.")
    else:
        link.symlink_to(source, target_is_directory=True)


def args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--darkline-source", type=Path, required=True)
    parser.add_argument("--violet-source", type=Path, required=True)
    parser.add_argument("--toolchain", type=Path, required=True, help="Rust toolchain root, including bin and lib")
    parser.add_argument("--cross-tools", type=Path, help="Violet bundled AArch64 clang and musl sysroot (guest only)")
    parser.add_argument("--cargo-home", type=Path)
    parser.add_argument("--target-dir", type=Path)
    parser.add_argument("--guest", action="store_true")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--test", action="store_true")
    mode.add_argument("--check", action="store_true", help="typecheck the full app and tests without linking")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--jobs", type=int, default=2)
    return parser.parse_args()


def build(options):
    darkline = check_source(options.darkline_source, PINS["darkline"])
    violet = check_source(options.violet_source, PINS["violet_semantic_sdk"])
    bind("darkline", darkline)
    bind("violet", violet)
    toolchain = options.toolchain.resolve(strict=True)
    compiler = toolchain / "bin/rustc"
    cargo = toolchain / "bin/cargo"
    output = options.target_dir or ROOT / "target" / ("guest" if options.guest else "host")
    output = output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    cargo_home = (options.cargo_home or Path(os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")))).resolve()
    env = dict(os.environ, CARGO_HOME=str(cargo_home), RUSTC=str(compiler), CARGO_TARGET_DIR=str(output))
    env["DYLD_LIBRARY_PATH"] = str(toolchain / "lib") + (":" + env["DYLD_LIBRARY_PATH"] if env.get("DYLD_LIBRARY_PATH") else "")
    prefixes = [(Path.home(), "/build/user"), (ROOT, "/build/pdfreader"),
                (darkline, "/build/darkline"), (violet, "/build/violet"),
                (cargo_home, "/build/cargo"), (toolchain, "/build/rust"), (output, "/build/target")]
    # Rust uses the last matching prefix, so narrower paths must come later.
    prefixes.sort(key=lambda entry: len(str(entry[0])))
    flags = [f"--remap-path-prefix={path}={replacement}" for path, replacement in prefixes]
    flags += ["-C", "debuginfo=0"]
    operation = "check" if options.check else "test" if options.test else "build"
    command = [cargo, operation, "--manifest-path", ROOT / "Cargo.toml",
               "--release", "--locked", "--jobs", str(options.jobs)]
    if options.check:
        command.append("--tests")
    if options.offline:
        command.append("--offline")
    if options.guest:
        if options.test or options.check or not options.cross_tools:
            raise ValueError("Guest builds require --cross-tools and use host tests separately.")
        stock = options.cross_tools.resolve(strict=True)
        seal = output / "relro-seal.o"
        run([compiler, "--edition=2021", "--crate-type=lib", "--emit=obj", "-C", "opt-level=2",
             "-C", "panic=abort", "-C", "relocation-model=pic", "-C", "codegen-units=1",
             "--target", TRIPLE, *flags, violet / "tools/relro_seal.rs", "-o", seal])
        triple_host = subprocess.check_output([str(compiler), "-vV"], text=True).split("host: ", 1)[1].splitlines()[0]
        crt = toolchain / f"lib/rustlib/{TRIPLE}/lib/self-contained"
        linker = toolchain / f"lib/rustlib/{triple_host}/bin/rust-lld"
        flags += ["-C", "target-cpu=cortex-a53", "-C", "target-feature=-outline-atomics",
                  "-C", "linker-flavor=ld.lld", "-C", "relocation-model=pic", "-C", "link-self-contained=no",
                  "-C", "strip=symbols"]
        for argument in ["-pie", "--no-dynamic-linker", "-static", "-z", "text", "-z", "relro",
                         crt / "rcrt1.o", crt / "crti.o", crt / "crtbeginS.o", f"-L{crt}",
                         seal, crt / "crtendS.o", crt / "crtn.o"]:
            flags += ["-C", f"link-arg={argument}"]
        env["CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER"] = str(linker)
        env["CC_aarch64_unknown_linux_musl"] = str(stock / "bin/clang")
        env["AR_aarch64_unknown_linux_musl"] = str(stock / "bin/llvm-ar")
        env["CC_SHELL_ESCAPED_FLAGS"] = "1"
        cflags = [f"--target={TRIPLE}", f"--sysroot={stock / 'sysroot' / TRIPLE}", "-mcpu=cortex-a53"]
        for path, replacement in prefixes + [(stock, "/build/cross")]:
            cflags.extend(f"-f{name}-prefix-map={path}={replacement}" for name in ("file", "debug", "macro"))
        env["CFLAGS_aarch64_unknown_linux_musl"] = shlex.join(cflags)
        command += ["--target", TRIPLE]
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    run(command, env=env)
    if options.test or options.check:
        return
    binary = output / (TRIPLE if options.guest else "") / "release/pdfreader"
    if options.guest:
        sys.path.insert(0, str(violet / "tools"))
        import elf_check
        data = binary.read_bytes()
        details = elf_check.inspect(data, "aarch64")
        if not details or not details["pie"] or elf_check.problems(details):
            raise ValueError("Guest binary failed Violet's native ELF verification.")
        forbidden = [str(path).encode() for path, _ in prefixes] + [str(stock).encode()]
        if b"/build/user/" in data or any(value in data for value in forbidden) or re.search(
            rb"/Users/[^/\x00\s]+/|/home/[^/\x00\s]+/|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{36,}", data
        ):
            raise ValueError("Guest binary contains a local path or credential-shaped value.")
        build_dir = ROOT / "build"
        build_dir.mkdir(exist_ok=True)
        artifact = build_dir / "pdfreader.vbdl"
        # VBDL walks the entire source directory. Pack only a fresh, verified executable.
        with tempfile.TemporaryDirectory(prefix="pdfreader-bundle-", dir=build_dir) as temporary:
            staging = Path(temporary)
            bundle = staging / "bundle"
            bundle.mkdir()
            shutil.copy2(binary, bundle / "pdfreader")
            candidate = staging / "pdfreader.vbdl"
            run([sys.executable, violet / "tools/vbundle.py", "--dir", bundle, "--entry", "pdfreader", "-o", candidate])
            run([sys.executable, violet / "tools/vbundle.py", "--inspect", candidate])
            os.replace(candidate, artifact)
    else:
        print(binary)


if __name__ == "__main__":
    try:
        build(args())
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        raise SystemExit(str(exc))
