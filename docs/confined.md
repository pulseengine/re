# re, confined on your Mac

`re confined` starts the normal text interface inside [zwinger](https://github.com/pulseengine/zwinger).
The agent works in a copy of your repository. You fetch its work and read it before you use it.

macOS only, with a model server on the same Mac or with a hosted model.

## Before the first start

1. Install `re` and `zwinger` 0.1.9 or later, for example in `~/.local/bin`.
2. For a model on this Mac: in LM Studio, load it and start the server (Developer tab, port 1234).
   For a hosted model, see the next section.

## A hosted model

Put the provider's key into a file of its own, readable by you only (`chmod 600`). Then name the
provider in the config file that `re config-path` names:

```toml
[[provider]]
name = "mistral"
url = "https://api.mistral.ai"
model = "mistral-small-2603"
token_file = "~/.config/re/mistral-key"
top_k = false
reasoning_effort = false

[confined]
provider = "mistral"
input_per_mtok = 0.1275     # the provider's price per million tokens; look it up
output_per_mtok = 0.51
max_cost = 1.00             # the most one session may cost
max_month = 15.00           # the most all confined sessions of a month may cost
currency = "EUR"            # the prices' and the limits' currency
```

- **What leaves the Mac:** what the agent reads in the project goes to the provider. `re` says so
  before every session and starts only when you press `y`. That includes any secret the agent
  happens to read, for example in a `.env` file that is committed to the project.
- **The key** stays with the part of `re` outside the session, which adds it to each request. `re`
  takes it from a file only, never from a variable.
- **The cost:** before each request `re` takes the most it can cost from both limits, and
  sends nothing that could pass one, also with several sessions at a time. It counts what the
  provider reports, and the most possible when the report is missing, for example after `esc`. At a
  limit the agent gets no more answers; quit with `ctrl+q`, and the work is committed as always.
- **Long conversations:** the older part is summed up before a conversation passes 100,000 tokens.
  `context_tokens` in `[confined]` sets another size.
- **At the end** `re` shows what the session and this month's sessions on this Mac cost. A month
  is counted in UTC, for one `currency` and one `--state-dir`. Other use of the same key is not in
  there, so set a monthly limit for the key at the provider too.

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
uncommitted, in the session's copy. It does the same when you close the window; what it would have
printed is then in `fetch.txt` in the newest `re-…` folder under `~/.local/state/re/confined`.
Only after a crash of `re` or of the Mac is that last commit missing.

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
| Ask | the model server on this Mac, for its list of models and for chat answers, text only; or the one hosted model, through `re`, for chat answers |

## What it cannot reach

- Your own clone, and every other file in your home folder: other projects, `~/.ssh`, keychains, mail.
- The internet, other ports on this Mac, and anything else the model server or the provider offers.
  With a hosted model, its chat is the one way out. So no web search, no push, no package downloads.

`re confined` asks zwinger about these rules before each start, and does not start if an answer is wrong.

## Good to know

- `re` gives the session no token from your shell's environment or its own config file. Start it
  from a terminal in which no secret is set.
- The session can read no `token_file` in your config, whichever provider it belongs to. If one is
  missing, its variable is empty or not set, or its path has `..`, a control character or one of
  `* ? [ {`, `re` names the provider and does not start, even if you use a local model.
- A secret in your branch's history is in the copy too, and the model sees what it reads.
- If `~/.cargo/config.toml` names a login, a proxy, a variable or any web address, the session
  cannot read it, and cargo does not run there. `re` says so at the start.
- Files kept with Git LFS stay pointers in the copy. A partial clone cannot be the start, nor a
  repository of another user.
- A git repository that the agent makes inside its copy does not come along with the fetch.
- The rules are checked by tests, not proven, and rest on a macOS feature that Apple has deprecated.
- Not in this version: MCP servers, GitHub Copilot, saved sessions and prompt
  history. Changes on the settings page last until you quit.
