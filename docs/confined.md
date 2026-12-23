# re, confined on your Mac

`re confined` starts the normal text interface inside [zwinger](https://github.com/pulseengine/zwinger).
The agent works in a copy of your repository. You fetch its work and read it before you use it.

macOS only, with a model server on the same Mac.

## Before the first start

1. Install `re` and `zwinger` 0.1.9 or later, for example in `~/.local/bin`.
2. In LM Studio, load a model and start the server (Developer tab, port 1234).

## Start

```sh
cd ~/git/my-project     # your own clone
re confined
```

`re` clones your current branch, with its history, into a new folder and starts there. Other
branches, changes you have not committed, and ignored files such as `.env` are not in it.

`re confined --check` says what a session could reach and starts nothing. If your model server
uses another port, put it in the config file that `re config-path` names:

```toml
[server]
url = "http://127.0.0.1:1234"
```

## Stop

`ctrl+q` quits. `esc` stops the answer that is running. `re` then commits what the agent left
uncommitted, in the session's copy.

If you close the window instead, that last commit is missing. The commands to get the rest are in
`fetch.txt` in the newest `re-…` folder under `~/.local/state/re/confined`.

## Get the work

At the end `re` prints four commands for your own clone: go there, fetch the session's branch
under a new name, show its commits, show the difference. They change neither your branch nor your
files. **Read the changes before you build or push them.**

**Treat the session's folder as untrusted.** Do not open it in an editor, build in it, use git in
it or go there in a terminal. The printed commands are the way in.

Each session leaves its folder in `~/.local/state/re/confined`. `re` never deletes one.

## What it may reach

| | |
|---|---|
| Read and write | its own copy of the project, and a temporary folder that is new for each session |
| Read | the system, Homebrew, and the Rust toolchain in `~/.cargo` and `~/.rustup` |
| Ask | the model server on this Mac, for its list of models and for chat answers, text only |

## What it cannot reach

- Your own clone, and every other file in your home folder: other projects, `~/.ssh`, keychains, mail.
- The internet, other ports on this Mac, and anything else the model server offers. So no web
  search, no push, no package downloads.

`re confined` asks zwinger about these rules before each start, and does not start if an answer is wrong.

## Good to know

- `re` gives the session no token from your shell's environment or its own config file. Start it
  from a terminal in which no secret is set.
- A secret in your branch's history is in the copy too, and the model sees what it reads.
- If `~/.cargo/config.toml` names a login, a proxy, a variable or any web address, the session
  cannot read it, and cargo does not run there. `re` says so at the start.
- Files kept with Git LFS stay pointers in the copy. A partial clone cannot be the start, nor a
  repository of another user.
- A git repository that the agent makes inside its copy does not come along with the fetch.
- The rules are checked by tests, not proven, and rest on a macOS feature that Apple has deprecated.
- Not in this version: hosted models, MCP servers, GitHub Copilot, saved sessions and prompt
  history. Changes on the settings page last until you quit.
