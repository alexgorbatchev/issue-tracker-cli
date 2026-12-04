---
created_on: 2026-11-01 10:52
last_modified: 2026-11-30 17:55
status: current
---

# issue-tracker-cli

CLI that manages projects and tickets held in one private GitHub repository, with boards, atomic claims, and attachments.

## Commands
- **Prepare Dependencies:** `just setup`
- **Build Local Binary:** `just build` (optimized, to `bin/issue-tracker`)
- **Run CLI with Arguments:** `just run [args...]`
- **Run CLI in Agent Mode:** `just run-ai [args...]` (`AGENT=1`)
- **Run Tests:** `just test`
- **Check Coverage:** `just coverage` (fails under 90% line or function coverage)
- **Run Static Analysis & Tests:** `just check` (formatting, Clippy with warnings as errors, tests, and coverage; CI and the release workflow run it; CI also lints and tests on macOS and Windows, and its `build` job is the check `main` requires)
- **Run Linter / Static Analysis:** `just lint` (Clippy)
- **Format Source Code:** `just fmt`
- **Publishing:** `scripts/publish-release.sh` publishes a release and can be repeated after a partial failure.
- **Record Runs:** `PARITY_RECORD=1 cargo test --test parity` rewrites `tests/parity/scenarios.json` after a deliberate behavior change. Review the difference.
- **Release:** set the version in `Cargo.toml` and push an annotated `vX.Y.Z` tag with release notes. `.github/workflows/release.yml` repeats the CI checks and publishes the archives with `checksums.txt`; running it by hand builds them without publishing.

## Setup & Environment
- **Prerequisites:** Rust, `just`, `cargo-llvm-cov`, Git, and `gh` for image and video uploads and for the `account` and `agent_account` settings.
- **Temporary Files:** Temporary file operations use `.tmp/` within the project root. It is shared by concurrent sessions and tools, so each task creates its own child, such as with `mktemp -d .tmp/<task>.XXXXXX`, and removes only that child. No recipe removes `.tmp/` itself.
- **Layout:** `src/cli/` holds commands and output, `src/tracker/` holds GitHub operations, `src/github/` holds HTTP, the GitHub CLI's login, and the current repository, `src/config.rs` resolves settings, `tests/support/` runs the built binary against a local GitHub, and `skills/issue-tracker/` holds the agent skill.
- **History:** The last Go revision is on the `go-legacy` branch. Its metadata caches and configuration must keep working, and caches this tool writes stay byte for byte the same as its.

## Conventions
- **Output Formatting & No Decorative Headers:** All CLI output must be plain text without emojis across all modes.
- **Help Screens & Terminal Width:** Help is rendered by `cli-command-kit` from the command tree in `src/cli/spec.rs`, which is the only definition of commands, arguments, flags, and their rules.
- **Argument Errors:** Agents parse them, so their wording and the order of the checks in `src/cli/parse.rs` are part of the interface.
- **Agent Mode (`AGENT=1`):** Lists print tab-separated rows and results print `OK:`, `WARN:`, or `ERR:` prefixes. Use `cli_command_kit::Mode`.
- **Displayed Paths:** Print every path through `config::fold_home`.
- **API Budget:** Make the fewest GitHub calls that give a correct result, and follow [GITHUB-RATE-LIMITING.md](GITHUB-RATE-LIMITING.md). Batch reads into one GraphQL request. Assert a request count in tests for every command that calls GitHub.
- **Never Cache Responses:** A response cache can replay mutations and stored 429 responses. Cache only the IDs in `Metadata`, never ticket data.
- **Claims:** A claim is the ref `refs/claims/<number>` in the tracker repository, created through REST. GitHub rejects a second create, which makes it the only atomic operation this tool has; labels, assignees, milestones, and project fields accept concurrent writers. GraphQL cannot see this namespace.
- **Handoffs:** A project's repository holds one open handoff, enforced by creating the ref `refs/handoffs/<owner>/<repo>` before the ticket; two path segments keep slots from colliding as files and directories. Create the ticket with the `handoff` label in `createIssue` so it is never ready work in between, and free the slot when no ticket was created. Read open handoffs through the issues connection, never search, whose index trails new issues; a missing handoff does not prove a free slot, because a create may hold it, so free one only on `handoff drop --free-slot`. `handoff take` confirms its claim against a fresh read, because a winner deletes its claim after closing; it runs the branch check before closing, gives the claim back when the close fails, and returns the handoff with any error after the close so its contents are printed.
- **Readiness Follows Beads:** A ticket is ready when it has a project, is open, does not have the `blocked` label, has no open blockers, no blocked parent or grandparent, and no open sub-issues, is not in Doing or Done, and is neither a handoff nor an epic. An unrouted ticket is an inbox item until someone gives it a project on GitHub; never claim it or route it from the CLI on its own. A parent with open sub-issues waits for them, so that the work gets claimed rather than its container. The `blocked` label applies only to the ticket that carries it; a parent or grandparent counts as blocked only through open blockers. Within a priority, ready tickets of an epic with a ticket in Doing come first; derive that from the tickets the ready listing already reads, never from extra requests.
- **Epics:** An epic is a ticket with the `epic` label, and the only hierarchy the CLI writes; its sub-issues are its tickets. Set the label inside `createIssue` so an epic is never ready work, even with no tickets. Epics are never claimed, stay in Todo until closed, and never nest: refuse an epic as a sub-issue and a parent for an epic before writing anything. `issue close` reads the parent in full with the ticket, so closing an epic's last open ticket closes the epic with one extra write and no extra read. GitHub allows 100 sub-issues per parent, closed ones included, and fails a write past that; refuse an addition that would exceed it before writing anything, using `subIssuesSummary.total` from the read the epic checks already make. Reserve the `epic` and `handoff` labels for their commands in `issue create --label` and `issue label`.
- **Project Membership:** A ticket belongs to a project through its `repo:<name>` label or by being on its board, and the label wins if they disagree. People creating tickets inside a board fill in no routing, so read commands treat board membership as routing and never write the label back. A component's label wins over its repository's. On a repository's board, an unlabelled ticket belongs to the component its `Component` field value names, or else to the repository.
- **Project Registration:** A project exists when a `repo:<name>` label's description holds `owner/name`. `project add` names a repository of the tracker's owner `<name>` and any other owner's `<owner>/<name>`, and keeps the name of a repository already registered. A component exists when a `repo:<name>/<component>` label's description holds `owner/name:<path>`, where `<name>` is its repository's project name and the component holds no slash, so a name splits at its last slash; it has no board of its own and uses its repository's, whose single-select `Component` field holds one option per component. Read that field through the board's `fields` connection, because `field(name:)` fails the whole query on a board without it. Send existing options back with their IDs when changing options, or GitHub clears every ticket's value. Write the label last so a failed `project add` can simply be repeated, but read it first: `project rm` keeps a label as `removed: <registration>`, and only that registration may take it back, because the label carries the removed project's closed tickets. A legacy component registration with no room for the prefix keeps `removed: owner/name`, which only a component of that repository under the same label may take back. Refuse any other label that holds tickets before writing anything; reuse one with no tickets, and compare repositories without regard to case. Link boards to the tracker repository only, never to a code repository.
- **Component Cache Coherence:** A component registered on another machine causes no cache miss, so every query that scopes to a repository project also reads its component labels and refreshes the cache once when they differ. Do not add a request for this check.
- **Secrets on the Wire:** Send the GitHub token only to GitHub's API hosts and to URLs matching `ATTACHMENT_URL`. `github::http::Client` follows redirects itself and drops the token once one leaves the site; never copy it onto a redirect.
- **Attachment Storage:** GitHub's attachment endpoint accepts only images and video, so other files are assets of the tracker's `attachments` prerelease. Upload media through `gh` so that it rewrites body references; send it the body on standard input. Asset names start with the ticket number; removal deletes assets before rewriting links, and pruning only touches names this tool wrote.
- **Owner-Only Commands:** Mark a command `owner_only` in the command tree when it changes what only the tracker's owner can, such as boards under the owner, registration labels, or issues moved out of the owner's repositories. It then acts as `account` even when `agent_account` applies.
- **Hermetic Tests:** All tests must remain offline. Unit tests use `github::fake` as the transport. Tests of the built binary go through `tests/support`, whose HTTPS proxy answers every host on a scratch machine with its own home, caches, `gh`, and token.

## Agent Skill
- The skill bundle lives under `skills/issue-tracker/`: `SKILL.md` holds the common workflow and routes to conditional references. Never embed it in the binary.
- `issue-tracker skill` prints install instructions through `cli-command-kit`, and every agent help screen starts with an alert to read it.
- The version comes from `Cargo.toml`; never write it anywhere else.
- Update the skill in the same change as any command, argument, flag, default, environment variable, output, error, or side-effect change. Verify it against the implementation, update `last_modified`, and run `just check`. `the_skill_documents_the_whole_interface` verifies reference routing and compares the complete bundle with the live command tree.
- Write affirmative usage instructions and factual contracts in the skill. Keep development instructions and prohibitions in this file.

## Boundaries
- **Always:** For code changes that alter executable behavior, add or update meaningful behavioral tests. Require at least 90% line coverage and 90% function coverage, measured with `cargo llvm-cov` by `just coverage`. Do not weaken coverage gates or make token test edits.
- Select checks by affected inputs under the `programming` skill. Run the aggregate `just check` when its full scope applies or an existing protected gate requires it.
- **Always:** Persist standing project instructions in this file and update the relevant rule in place.
- **Never:** Record task history, progress, handoffs, or dated user amendments in `AGENTS.md`.
- **Never:** Name a private tracker repository, or include ticket content, in this public repository.
- **Never:** Commit compiled binaries (e.g. `bin/issue-tracker`) to git.
- **Never:** Publish releases, tags, packages, or production deployments automatically without explicit user authorization.
