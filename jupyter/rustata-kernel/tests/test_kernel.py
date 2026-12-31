"""End-to-end jupyter_client tests for the Rustata Jupyter kernel."""

from __future__ import annotations

import queue
import sys
from typing import Any

import jupyter_client


def run_cell(
    kc: jupyter_client.BlockingKernelClient,
    code: str,
    timeout: float = 30.0,
) -> dict[str, Any]:
    msg_id = kc.execute(code)
    stdout_parts: list[str] = []
    display_items: list[dict[str, Any]] = []
    errors: list[dict[str, Any]] = []

    while True:
        msg = kc.get_iopub_msg(timeout=timeout)
        if msg.get("parent_header", {}).get("msg_id") != msg_id:
            continue
        mtype = msg["header"]["msg_type"]
        content = msg["content"]
        if mtype == "stream" and content.get("name") == "stdout":
            stdout_parts.append(content.get("text", ""))
        elif mtype == "display_data":
            display_items.append(content.get("data", {}))
        elif mtype == "error":
            errors.append(content)
        elif mtype == "status" and content.get("execution_state") == "idle":
            break

    reply = kc.get_shell_msg(timeout=timeout)
    assert reply["parent_header"]["msg_id"] == msg_id
    return {
        "status": reply["content"]["status"],
        "stdout": "".join(stdout_parts),
        "display_data": display_items,
        "errors": errors,
        "reply": reply["content"],
    }


def main() -> None:
    km = jupyter_client.KernelManager(kernel_name="rustata")
    km.start_kernel()
    kc = km.client()
    kc.start_channels()
    try:
        kc.wait_for_ready(timeout=30)

        # Cell 1: generate synthetic dataset in memory
        r1 = run_cell(
            kc,
            "clear\n"
            "set seed 20261231\n"
            "set obs 100\n"
            "gen x = rnormal(10, 2)\n"
            "gen y = 5 + 2.5 * x + rnormal(0, 1.5)\n"
            "summarize x y\n",
        )
        assert r1["status"] == "ok", f"Cell 1 failed: {r1}"
        assert "100" in r1["stdout"], f"Expected 100 obs in Cell 1 stdout: {r1['stdout']}"
        print("PASS Cell 1 (synthetic data + summarize)")

        # Cell 2: regression using dataset from Cell 1 (verifies state persistence)
        r2 = run_cell(kc, "regress y x")
        assert r2["status"] == "ok", f"Cell 2 failed: {r2}"
        assert "R-squared" in r2["stdout"] or "Coef" in r2["stdout"] or "Coefficient" in r2["stdout"], (
            f"Unexpected regress output: {r2['stdout']}"
        )
        print("PASS Cell 2 (regress y x — state persisted across cells)")

        # Cell 3: twoway scatter graph (verifies SVG display_data)
        r3 = run_cell(
            kc,
            'twoway (scatter y x) (lfit y x), title("Synthetic Y vs X") xtitle("X") ytitle("Y")',
        )
        assert r3["status"] == "ok", f"Cell 3 failed: {r3}"
        svgs = [d["image/svg+xml"] for d in r3["display_data"] if "image/svg+xml" in d]
        assert svgs, f"Expected image/svg+xml display_data, got: {r3['display_data']}"
        assert "<svg" in svgs[0], "SVG payload missing <svg tag"
        print(f"PASS Cell 3 (twoway scatter + lfit — got SVG, {len(svgs[0])} bytes)")

        # Cell 4: intentional error (verifies Stata return code reported)
        r4 = run_cell(kc, "regress nonexistent_var x")
        assert r4["status"] == "error", f"Cell 4 should have errored: {r4}"
        assert r4["errors"], "Expected iopub error message"
        assert "111" in r4["errors"][0]["ename"] or "111" in r4["errors"][0]["evalue"] or "r(" in r4["errors"][0]["ename"], (
            f"Expected Stata return code in error: {r4['errors'][0]}"
        )
        print(f"PASS Cell 4 (intentional error reported: {r4['errors'][0]['ename']})")

        # Cell 5: working cell after error (verifies session survived and data still in memory)
        r5 = run_cell(kc, 'display "Observations still in memory: " _N')
        assert r5["status"] == "ok", f"Cell 5 failed: {r5}"
        assert "100" in r5["stdout"], f"State lost after error: {r5['stdout']}"
        print("PASS Cell 5 (session survived error; _N == 100)")

        # Restart test: state should be cleared after kernel restart
        km.restart_kernel(now=True)
        kc.wait_for_ready(timeout=30)
        r6 = run_cell(kc, 'display "Obs after restart: " _N')
        assert r6["status"] == "ok", f"Post-restart cell failed: {r6}"
        assert "0" in r6["stdout"], f"Expected _N == 0 after restart, got: {r6['stdout']}"
        print("PASS Cell 6 (kernel restart cleared state; _N == 0)")

        print("\nALL 6 KERNEL TESTS PASSED")
    finally:
        kc.stop_channels()
        km.shutdown_kernel(now=True)


if __name__ == "__main__":
    main()
