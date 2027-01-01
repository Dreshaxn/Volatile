#---------------------------------------------------------------------------------------------
#  Copyright (c) Microsoft Corporation. All rights reserved.
#  Licensed under the MIT License. See License.txt in the project root for license information.
#--------------------------------------------------------------------------------------------
"""Checks practice slices on a real package: cuts functions out of it and imports every result.

Usage: slice_soak.py <volatile-engine> <repository> <new output folder> [count] [seed]

This imports, and so runs, code from the repository. Only use it on code you trust.
"""

import concurrent.futures
import json
import pathlib
import random
import subprocess
import sys

IMPORT = """
import importlib, sys
value = importlib.import_module(sys.argv[1])
for part in sys.argv[2].split("."):
    value = getattr(value, part)
"""


def main() -> int:
    engine, repository, output = sys.argv[1:4]
    count, seed = (int(value) for value in (*sys.argv[4:6], *("150", "1")[len(sys.argv) - 4 :]))
    process = subprocess.Popen([engine, "serve", "--stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    next_id = 0

    def call(method: str, **params):
        nonlocal next_id
        next_id += 1
        process.stdin.write(json.dumps({"jsonrpc": "2.0", "id": next_id, "method": method, "params": params}) + "\n")
        process.stdin.flush()
        return json.loads(process.stdout.readline())

    print(call("index/open", root=str(pathlib.Path(repository).resolve()))["result"])
    symbols = call("symbol/search", query="", limit=1_000_000)["result"]
    kinds = {symbol["id"]: symbol["kind"] for symbol in symbols}

    def is_importable(symbol) -> bool:
        parent = symbol["qualifiedName"].rpartition(".")[0]
        return symbol["kind"] != "class" and (not parent or kinds.get(f"{symbol['path']}:{parent}") == "class")

    candidates = [symbol for symbol in symbols if is_importable(symbol)]
    random.Random(seed).shuffle(candidates)
    jobs, rejected = [], 0
    for symbol in candidates[:count]:
        response = call("learning/slice", targets=[symbol["id"]])
        if "error" in response:
            rejected += 1
            print("rejected", symbol["id"], response["error"]["message"])
            continue
        folder = pathlib.Path(output, str(len(jobs)))
        for file in response["result"]["files"]:
            target = folder / file["path"]
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(file["text"])
        jobs.append((symbol, folder))
    process.stdin.close()

    def run(symbol, folder) -> str:
        module = symbol["path"].removesuffix(".py").removesuffix("/__init__").replace("/", ".")
        command = [sys.executable, "-S", "-c", IMPORT, module, symbol["qualifiedName"]]
        result = subprocess.run(command, cwd=folder, capture_output=True, text=True, timeout=60)
        return "" if result.returncode == 0 else (result.stderr.strip().splitlines() or ["failed"])[-1]

    def check(job) -> tuple[str, str]:
        symbol, folder = job
        error = run(symbol, folder)
        # A module that does not import in the original either says nothing about the slice.
        return ("original", "") if error and run(symbol, repository) else ("failed" if error else "ok", error)

    with concurrent.futures.ThreadPoolExecutor(5) as executor:
        results = list(executor.map(check, jobs))
    for (symbol, folder), (state, error) in zip(jobs, results):
        if state == "failed":
            print("failed", symbol["id"], folder, error)
    totals = {state: sum(result[0] == state for result in results) for state in ("ok", "failed", "original")}
    print({**totals, "rejected": rejected})
    return 1 if totals["failed"] else 0


if __name__ == "__main__":
    sys.exit(main())
