# Dispatch measurements

On Linux with Valgrind and the workspace-pinned Gungraun runner, run the following on the base revision and then the candidate in the same clean target directory.

```sh
just bench-instructions --save-baseline=base
# Switch to the candidate with the same toolchain and benchmark.
just bench-instructions --baseline=base --save-summary=json
python3 scripts/instruction_report.py --paired
```

For a standalone measurement use `just bench-instructions --save-summary=json` and omit `--paired`. Run `python3 scripts/test_instruction_report.py` to check the reader on any host.

Lower Callgrind instruction counts per fixed batch are better. Inspect plain dispatch, authenticated dispatch, wide schemas, encoding and decoding separately. Preserve protocol tests, request mix and the existing 5% regression gate. Repeat on the same host before accepting an improvement. If the fixtures or toolchain change, establish a new baseline.

The CI job summarizes Gungraun schema 7 after a successful benchmark. A failed regression remains visible in the original benchmark log. This report requires no hosted credentials and does not submit results externally.
