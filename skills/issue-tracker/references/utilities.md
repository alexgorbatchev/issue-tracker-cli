# Skill installation, help, and completion

`issue-tracker skill` prints how to install this skill. `issue-tracker skill install <dir>` downloads the skill and its references with Git into `<dir>/issue-tracker`, creating missing parents, and prints `installed: <path>`; it fails when `<dir>/issue-tracker` exists.

`issue-tracker completion bash`, `issue-tracker completion fish`, `issue-tracker completion powershell`, and `issue-tracker completion zsh` print that shell's completion script; each takes `--no-descriptions` bool, default false, to leave out descriptions.

`issue-tracker help [command]` prints help for a command. `--help`, `-h` bool prints help on any command, and `--version`, `-v` bool prints the version.
