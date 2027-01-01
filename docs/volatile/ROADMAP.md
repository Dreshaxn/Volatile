# Volatile roadmap

The order follows one rule: the complete P0 workflow comes before any secondary feature. Status is tracked in [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md), and context is in [HANDOFF.md](HANDOFF.md).

| # | Milestone | Done when | State |
| --- | --- | --- | --- |
| 0 | Branded fork that builds and starts | The app starts as Volatile with its own data folders | Done, small gaps |
| 1 | Engine | Selection, plan, slice, render and inspect work over JSON-RPC, with tests and benchmarks | Done |
| 2 | Extension skeleton and engine client | Right-click on a function shows the resolved scope and planned tasks | Done |
| 3 | Sessions and practice files | A session creates practice files, hides the target, survives a restart and never overwrites work | Done |
| 4 | Plan and progress UI | Activity bar view with plan, progress, dependencies and references; status bar; task navigation | **Next** |
| 5 | Difficulty 1–3 and hints without AI | Levels can be changed without losing work; five hint steps | Not started |
| 6 | Evaluation | All five result kinds are distinguished; tests run only with consent | Not started |
| 7 | Compare, reset, restart, reveal, resume, source refresh | The definition of done passes without AI in a launched build | Not started |
| 8 | AI providers and mentor | Streaming, cancellation, validated structured output, keys in `SecretStorage`; the full definition of done passes | Not started |
| 9 | Hardening | Large slices under 200 ms; session restoration measured; remaining documents; branding gaps | Not started |
| 10 | P1: exploration, dependency graph, tangents, Nudge, references | Engine support for the first two exists | Engine part done |
| 11 | P2: knowledge tracking interfaces, levels 4 and 5, more languages, packaging the engine per platform | | Not started |

Milestone 7 comes before the mentor on purpose. The workflow has to work without AI, and this shows that it does.
