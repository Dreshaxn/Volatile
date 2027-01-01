# Volatile implementation status

Updated 2026-12-31. `[x]` works and is tested, `[~]` is partial, `[ ]` is not started. Compiling does not count as working.

## P0

### Branding
- [x] Product identity, data folders, URL protocol, icons, window title (seen in a launched build)
- [~] Watermarks (files replaced; high contrast not seen on screen)
- [ ] First-run dialog ("Welcome to VS Code", Copilot sign-in) and the built-in chat in the secondary sidebar
- [x] Activity bar container with the Volatile icon

### Selection
- [x] Engine: cursor, selection, whole file, several selections, ambiguous, unsupported, UTF-16 positions
- [x] `Volatile: Rebuild in Isolation` in the editor, the Explorer (one or several files) and the Command Palette: shows the resolved scope, asks when it is ambiguous, explains when there is nothing to rebuild
- [ ] Directories, and the commands Explain Selection, Explore Dependencies, Ask About Selection and Trace Execution

### Learning plan
- [x] Engine: tasks, references, order, prerequisites, cycles, shared dependencies, related tests, concepts, open references
- [x] A quick pick shows the plan and starts the practice at the chosen task
- [x] Plan view: tasks with order, prerequisites and progress, references, notes about left-out code and changed originals; follows the editor; status bar item; next and previous task
- [ ] Titles, descriptions, acceptance criteria, completion (needs evaluation), optional AI enrichment

### Isolated reconstruction
- [x] Engine: runnable slices, stubs, omitted definitions, reset and restore of one symbol
- [x] Practice files on disk with every task hidden, separate from the original and from other practices, marked with a badge
- [ ] Backups, reset, reveal, compare

### Difficulty
- [x] Engine: building blocks for levels 1–3 (step facts, stubs, markers)
- [ ] Scaffolding text, changing levels, level 4 worksheet, level 5

### Mentor
- [ ] Provider interface, Anthropic, OpenAI-compatible, SecretStorage, streaming, cancellation
- [ ] Mentor view, context selection, hint ladder, prompt-injection boundaries

### Evaluation
- [x] Engine: syntax, undefined names, placeholders, signature comparison, unused calls
- [ ] Test runner with consent, baseline run, result kinds, result view, AI review

### Sessions
- [x] Engine: file and symbol fingerprints
- [x] Versioned storage with atomic writes; `Volatile: Resume Practice`; unsaved work, cursor and current task survive a restart
- [~] Changes in the original are shown in the plan view; refresh is not started

## P1 and P2
- [~] Exploration, graph and static trace (engine only)
- [ ] Tangents, Nudge, contextual references, knowledge tracking

## Engine client
- [x] Typed protocol with a runtime check of every response, cancellation, structured errors, restart with a limit
- [x] One engine per workspace folder, started by the first question; follows unsaved text, files and folders
- [x] 22 extension tests: a fake process, the real binary, the session store, the plan view, and the commands in an extension host

## Engine quality
- [x] Protocol tests against the real process, cancellation, malformed input, deep nesting
- [x] 76 tests pass; clippy and rustfmt are clean
- [x] Dependencies are followed through re-exports, `self`, `cls` and any other receiver name
- [x] File events follow the same rules as opening: ignored files stay out, and a moved or deleted folder stands for its files
- [x] Slices import: 234 of 240 sampled pip functions; the other 6 do not import in the original either
- [x] Benchmarks recorded in [HANDOFF.md](HANDOFF.md#8-validation-results)
- [~] Performance targets: all met except large practice slices and the slowest plans on 75,000 symbols
- [ ] Packaging the binary with the product

## Documents
- [x] HANDOFF, ROADMAP, IMPLEMENTATION_STATUS
- [ ] ARCHITECTURE, DEVELOPMENT, ENGINE_INTEGRATION
