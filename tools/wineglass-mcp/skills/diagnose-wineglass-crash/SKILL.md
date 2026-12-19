---
name: diagnose-wineglass-crash
description: Use when Wineglass fails to launch, exits unexpectedly, hangs, stutters, loses audio, or shows a compatibility error and you need an evidence-based fix.
---

# Diagnose a Wineglass failure

Use this for the Wineglass translation layer, not for modifying the guest app. A diagnostic category is a lead. A build or smoke test is evidence for only what it exercised.

## 1. Identify the exact run

Record this before choosing a fix. Mark unavailable facts as **unknown**; never guess.

| Required evidence | What to record |
| --- | --- |
| Observed vs. expected | One specific action and the result: e.g. “Open the first menu; a window should appear, but the worker exits.” Distinguish a crash, visible hang, rendering issue, stutter, and successful exit with a feature missing. |
| Runtime and launch | Build ID (and source revision if known), host OS/architecture, launch time, and launcher vs. direct CLI, bundled vs. development, headless vs. windowed. Confirm the runtime that actually ran, not just the launcher version or the executable you meant to use. |
| Conditions | First/cold vs. repeat/warm, settings that affect the symptom, offline state, Debug logging state, and whether the same action worked in a comparable known-good build. For a stall, note duration/phase and whether frame and audio symptoms coincided. |
| Evidence | Worker outcome, exit code/signal if present, first relevant boundary (loader, import, CPU, display, audio, exit, launcher), and whether the category is only a hint. In shared reports use sanitized summaries, not raw private data. |

Use `latest_launch` and, if useful, `recent_failures(limit=3)`. Match the reported timestamp **and** build to the user's account of the event. The most recent log might belong to another launch. A development ID can be reused; don't claim it proves the exact source revision. Do not mix runs across builds, modes, or apps. If a mismatch cannot be resolved, get the missing fact rather than asking for repeated playtests.

| MCP result | Interpretation |
| --- | --- |
| `failed` + nonzero exit or signal | The worker recorded a failure. The footer doesn't identify the root cause. A signal is not proof of a specific CPU or guest fault. |
| `clean_exit` | Worker returned zero. A missing window, audio bug, save regression, or hung log viewer can still be real. |
| `no_exit_record` | No complete final footer. May be a live process, an interrupted log writer, or a shutdown without a recorded status. Not a confirmed crash. |
| Unclassified, truncated tail, missing logs | Evidence is incomplete. Check session/build and whether it launched through the log-writing path. A bounded tail may omit the first fault; silence is not proof that a subsystem was idle. |

## 2. Decision tree

1. **No matched run?** Confirm whether the real worker started, whether it was launched through the launcher, and which runtime path took effect. Separate a launcher failure from a worker failure. Do not use a different run to fill the gap.
2. **Have a matched run?** Follow the earliest observed failure, not the last warning. Start with the narrowest applicable row below. If you have only a vague category, confirm the boundary on a representative **authorized offline fixture** before changing code.
3. **Fixture can reproduce?** Keep the baseline build and settings fixed. For intermittent or first-use issues, capture first use in a fresh process and repeat the same action in that process; do not compare a cold old build to a warm new one. Use dedicated disposable fixture state, never delete personal settings/saves to simulate a cold run.
4. **Fixture cannot reproduce?** Document the gap and propose one specific next check or ask for one missing observation, only if it can change the diagnosis. No speculative patches and no promises of compatibility.

| Layer | Narrow check and likely code | Rule out before patching |
| --- | --- | --- |
| Bundle or runtime loading | Verify the fixture's platform/architecture, dependency resolution, and expected launch mode. Inspect `crates/wineglass-cli/src/bundle.rs` and `crates/wineglass-loader`. Test successful resolution of an ordinary dependency and a genuinely absent dependency separately. | Wrong/stale bundled runtime, wrong architecture, a case-sensitive path, or unsupported app protection. Do not work around the latter. |
| CPU | In `crates/wineglass-runtime/src/cpu.rs` and its modules, distinguish a missing decode from incorrect execution of an already supported instruction. Use a minimal synthetic CPU test and check affected registers, flags or lanes as applicable, plus a nearby passing case. | A downstream invalid instruction caused by earlier incorrect state, or an instruction found in a static scan but never executed. |
| Imports and frameworks | Distinguish unresolved import, wrong return value, and a valid unsupported error. Verify the documented API contract (return type, lifetimes, outputs and side effects) in `wineglass-frameworks` or `wineglass-objc`. Test both successful and invalid/absent cases. | An optional trace marker, a legitimate failure, or an incompatible call signature. Never return arbitrary zero or report a security check succeeded. |
| Graphics/lifecycle | Distinguish no window/guest lifecycle failure from no draw, wrong frame, and slow presentation. Compare the first frame and a repeated frame. Inspect `wineglass-frameworks` GLES/lifecycle and `wineglass-graphics`. | Don't infer shader compilation from first-use stutter. Headless output doesn't certify native Vulkan presentation. Isolate guest callback, resource work, and present only where there's evidence. |
| Audio or timing | Use a known audio fixture when available. Compare default (Debug logging off) and one narrowly instrumented run. Distinguish guest production, empty or silent samples, submission to the selected host backend, and audible output. | Successful endpoint open is not audible output. A stall at the same time as an underrun isn't proof the host audio backend caused it. No performance claim from one synthetic run. |
| Launcher/icons/log on Linux | Separate a launcher widget issue from guest rendering and a missing log viewer from missing log output. Test the launcher crate separately. On a real Linux session, use the same build and log setting; verify icons render without a Windows font, a viewer follows the correct worker, and enabled/disabled and close behavior match the documented setting. | Passing Windows UI tests or a Linux AppImage staging test does not show real Linux behavior. A live log viewer is not the worker. Check OS-specific defaults before assuming the worker crashed. |

An offline fixture cannot validate a live service, online game feature, external account, or controller. Record those separately; do not enable networking or change host policies to reproduce them.

## 3. Prove a minimal shared fix

1. **Red:** Add the smallest focused regression for the documented behavior. On the baseline it must fail for the same reason, not because of configuration, missing dependencies, or a fixture typo.
2. **Green:** Change the Wineglass layer that owns the contract. Preserve legitimate failure, existing checks, and behavior outside the case. No title-specific override, broad stub, ignored error, or disappearance of a log line substituted for correctness.
3. **Verify:** Run the regression, nearest negative case, and the affected crate. For a cross-layer change, also run the workspace check and real entry point on each supported platform you can access. Repeat the original safe reproduction on the new build under the same conditions. If no equivalent reproduction ran, report the fix as limited to the tested behavior.

**Minimal example:** A synthetic, unprotected guest asks for an ordinary dependency in its own bundle. Add a positive case asserting that a supported relative lookup finds the checked-in dependency, and keep a negative case asserting that an absent dependency still reports missing. Capture the positive test failing on the old loader and passing after fixing shared resolution. The negative test must still pass. The hello fixture doesn't exercise that lookup, so a passing hello alone is not evidence that the regression is fixed.

## 4. Exact local checks

Run only in an authorized checkout, with the intended Rust toolchain/dependencies installed. From the project root, on **Windows PowerShell or Linux**, run the relevant subset, then expand coverage as needed:

```sh
cargo test --locked -p wineglass-runtime
cargo test --locked -p wineglass-frameworks
cargo test --locked -p wineglass-cli
cargo test --locked --manifest-path crates/wineglass-launcher/Cargo.toml
cargo test --locked --workspace
```

For the basic first-party CLI smoke check, a zero exit and exactly `hello from iOS` are both required. Do not substitute an IPA. On **Windows PowerShell**:

```powershell
$out = cargo run --locked -q -p wineglass-cli --bin wineglass -- run fixtures/hello.macho --headless
if ($LASTEXITCODE -ne 0 -or ($out -join "`n") -cne 'hello from iOS') { throw 'Wineglass hello smoke test failed' }
```

On **Linux**:

```sh
out=$(cargo run --locked -q -p wineglass-cli --bin wineglass -- run fixtures/hello.macho --headless) &&
  test "$out" = 'hello from iOS'
```

For the MCP itself, run `python -B -m unittest discover -s tools/wineglass-mcp -v` using the dedicated Python environment. For the real stdio playtest round trip, set `WINEGLASS_TEST_RUNTIME` to an absolute path for the trusted, already-built `wineglass.exe` (Windows) or `wineglass` (Linux). If the runtime is not set, report that the real playtest check was skipped. For Linux-only regressions, report whether the UI was tested on a Linux desktop, just covered by unit tests, or not checked.

## 5. Stop, ask, or hand off

- Stop if the next step requires unsupported/protected code, bypassing controls, running an unknown binary, live network access, user credentials or saves, raw logs, or guest memory. Keep the report to the safe subset and describe what couldn't be verified. Do not weaken containment or authentication.
- Stop and clarify if the runtime identity is uncertain, the fixture does not exercise the suspected path, or the next useful step depends on explicit authorization or a platform you cannot access. An installed SDK, a test build, and a passing smoke check are different milestones.
- Default MCP tools read bounded log metadata; they do not capture live state, edit files, run arbitrary commands, or expose original logs. The optional named playtest runs only the fixed offline hello fixture. Use normal authorized developer tools for source changes. The prompt itself is static guidance and does not execute anything.
- Before sharing, strip private paths, URLs, credentials, IDs tied to the user's account, guest memory, game saves, and raw log lines. Never attach an IPA or full unreviewed log.

Copy this handoff and fill all fields, including uncertainty:

```text
Observed: [action, actual vs. expected; build, run, platform, mode; cold/warm]
Evidence: [worker outcome; first verified boundary; likely component vs. unknown]
Change: [shared behavior fixed or one concrete next check]
Verified: [baseline failure; tests/platforms that actually passed; same-path retest]
Unverified: [original app, live network, native UI, other platforms or other gaps]
```
