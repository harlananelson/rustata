"""Install the Rustata Jupyter kernelspec."""

from __future__ import annotations

import argparse
import json
import os
import sys
import tempfile
from pathlib import Path

from jupyter_client.kernelspec import KernelSpecManager

from .client import RustataClientError, find_rustata_cli

KERNEL_NAME = "rustata"
DISPLAY_NAME = "Rustata (Stata syntax)"


def install_kernelspec(
    user: bool = True,
    prefix: str | None = None,
    rustata_cli: str | None = None,
) -> str:
    env: dict[str, str] = {"RUSTATA_TELEMETRY": "0"}

    resolved_cli: str | None = None
    if rustata_cli:
        resolved_cli = str(Path(rustata_cli).expanduser().resolve())
    else:
        try:
            resolved_cli = find_rustata_cli()
        except RustataClientError:
            resolved_cli = None

    if resolved_cli:
        env["RUSTATA_CLI"] = resolved_cli

    spec = {
        "argv": [
            sys.executable,
            "-m",
            "rustata_kernel",
            "-f",
            "{connection_file}",
        ],
        "display_name": DISPLAY_NAME,
        "language": "stata",
        "interrupt_mode": "signal",
        "env": env,
    }

    with tempfile.TemporaryDirectory(prefix="rustata-kernelspec-") as td:
        spec_path = Path(td) / "kernel.json"
        spec_path.write_text(json.dumps(spec, indent=2) + "\n", encoding="utf-8")
        ksm = KernelSpecManager()
        dest = ksm.install_kernel_spec(
            td,
            kernel_name=KERNEL_NAME,
            user=user if prefix is None else False,
            prefix=prefix,
        )
    return dest


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(
        description="Install the Rustata Jupyter kernelspec."
    )
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument(
        "--user",
        action="store_true",
        default=True,
        help="Install into the current user's Jupyter data directory (default).",
    )
    scope.add_argument(
        "--sys-prefix",
        action="store_true",
        help="Install into sys.prefix (e.g. active virtualenv or conda env).",
    )
    scope.add_argument(
        "--prefix",
        type=str,
        default=None,
        help="Install into a specific prefix directory.",
    )
    parser.add_argument(
        "--rustata-cli",
        type=str,
        default=None,
        help="Path to the rustata-cli binary (written to kernel.json env.RUSTATA_CLI).",
    )
    args = parser.parse_args(argv)

    prefix = sys.prefix if args.sys_prefix else args.prefix
    user = False if prefix is not None else args.user
    dest = install_kernelspec(user=user, prefix=prefix, rustata_cli=args.rustata_cli)
    print(f"Installed kernelspec '{KERNEL_NAME}' to: {dest}")


if __name__ == "__main__":
    main()
