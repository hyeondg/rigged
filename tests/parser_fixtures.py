"""Local native parser fixtures; never download grammars during a process test.

The Rust grammar sources come from ``cargo test --workspace``.
An independent C parser comes from the pinned Neovim installation used by CI.
Set TEAMMATES_TEST_PARSER_ROOT to its parser directory to require that additional
language check, or TEAMMATES_TEST_RUST_SOURCE to an explicit cached crate directory.
"""

from __future__ import annotations

import atexit
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile


RUST_CRATE = "tree-sitter-rust-0.24.2"
RUST_QUERY = (
    "(function_item name: (identifier) @name body: (block) @body) @definition.function"
)
C_QUERY = """((function_definition
  declarator: (function_declarator declarator: (identifier) @name)
  body: (compound_statement) @body) @definition.public_api
  (#eq? @name "exposed"))
"""

_temporary: tempfile.TemporaryDirectory | None = None
_parser: Path | None = None


def rust_source() -> Path:
    explicit = os.environ.get("TEAMMATES_TEST_RUST_SOURCE")
    if explicit:
        path = Path(explicit).resolve()
        source = path if (path / "parser.c").is_file() else path / "src"
    else:
        cargo = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
        matches = sorted((cargo / "registry" / "src").glob(f"*/{RUST_CRATE}/src"))
        if not matches:
            raise RuntimeError(
                f"Cached {RUST_CRATE} sources are required. "
                "Run cargo test --workspace first, "
                "and set CARGO_HOME or TEAMMATES_TEST_RUST_SOURCE if using a custom Cargo directory."
            )
        source = matches[0]
    if not (source / "parser.c").is_file() or not (source / "scanner.c").is_file():
        raise RuntimeError(f"Incomplete pinned Rust parser sources at {source}")
    return source


def library_suffix() -> str:
    return (
        ".dylib" if sys.platform == "darwin" else ".dll" if os.name == "nt" else ".so"
    )


def compile_library(output: Path, sources: list[Path], include: Path) -> Path:
    compiler = shlex.split(os.environ.get("CC", "cc"))
    if not compiler or shutil.which(compiler[0]) is None:
        raise RuntimeError(
            "A C compiler is required for the native parser integration fixtures"
        )
    shared = "-dynamiclib" if sys.platform == "darwin" else "-shared"
    command = [
        *compiler,
        "-std=c11",
        "-O0",
        "-fPIC",
        shared,
        "-I",
        str(include),
        *(str(source) for source in sources),
        "-o",
        str(output),
    ]
    result = subprocess.run(command, capture_output=True, text=True, timeout=60)
    if result.returncode:
        raise RuntimeError(
            f"Native parser fixture compilation failed:\n{result.stderr}"
        )
    return output


def rust_parser() -> Path:
    global _temporary, _parser
    if _parser is None:
        _temporary = tempfile.TemporaryDirectory(prefix="teammates-parser-fixture-")
        atexit.register(_temporary.cleanup)
        source = rust_source()
        _parser = compile_library(
            Path(_temporary.name) / ("rust" + library_suffix()),
            [source / "parser.c", source / "scanner.c"],
            source,
        )
    return _parser


def invalid_abi_parser(directory: Path) -> Path:
    source = directory / "invalid-abi.c"
    source.write_text(
        '#include "tree_sitter/parser.h"\n'
        "static const TSLanguage grammar = { .abi_version = 0 };\n"
        "const TSLanguage *tree_sitter_invalid_abi(void) { return &grammar; }\n",
        encoding="utf-8",
    )
    return compile_library(
        directory / ("invalid-abi" + library_suffix()), [source], rust_source()
    )


def installed_c_parser() -> Path | None:
    explicit = os.environ.get("TEAMMATES_TEST_PARSER_ROOT")
    roots: list[Path] = []
    if explicit:
        roots.append(Path(explicit).resolve())
    elif executable := shutil.which("nvim"):
        roots.append(Path(executable).resolve().parent.parent)
    for root in roots:
        for directory in (
            root,
            root / "parser",
            root / "lib" / "nvim" / "parser",
            root / "share" / "nvim" / "runtime" / "parser",
        ):
            # Neovim can use .so names for Mach-O parsers on macOS as well.
            # The filename suffix need not match our compiler fixture suffix.
            for suffix in dict.fromkeys((library_suffix(), ".so", ".dylib", ".dll")):
                path = directory / ("c" + suffix)
                if path.is_file():
                    return path.resolve()
    if explicit:
        raise RuntimeError(
            f"TEAMMATES_TEST_PARSER_ROOT requires a native C parser, but none exists under {explicit}"
        )
    return None


def rust_language(**overrides) -> dict:
    language = {"name": "rust", "parser": str(rust_parser()), "extensions": ["rs"]}
    language.update(overrides)
    return language


def write_config(
    path: Path, languages: list[dict], documents: dict | None = None
) -> Path:
    config = {"schema_version": 1, "languages": languages}
    if documents is not None:
        config["documents"] = documents
    path.write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
    return path
