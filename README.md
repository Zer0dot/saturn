# Saturn

Saturn runs agents, tools and integrations on a shared canvas. The Dioxus web
client talks to the Rust runtime over [HTTP](saturn/docs/api/http.md) and
[server-sent events](saturn/docs/api/sse.md).

## Run locally

For packaged installs, see [self-hosting](selfhost/README.md). From a checkout,
choose one launcher mode:

- **Native:** `./dev.sh` builds and starts the local stack. Install Rust, the
  `wasm32-unknown-unknown` target, Dioxus CLI (`dx`) 0.7.9, Caddy, a C compiler,
  CMake and `pkg-config` first. Agents run as your OS user with access to your
  files. If you already have a VM data image, use `./dev.sh --native` to start a
  separate native canvas.
  Desktop windows open the new UI by default. NixOS builds the helper with
  the pinned selfhost flake. Elsewhere use the WebKitGTK 4.1 development
  package on Linux or Xcode on Apple silicon. Pass `--browser` or `--no-open`
  to skip the window build.
- **VM:** `./dev.sh --vm` boots the packaged guest, not local source. Install
  `saturn-selfhost` or set `SATURN_VM_LAUNCHER` to its path. On Linux, add
  `--mount "$PWD":/data/workspace/project` to share this checkout.
- **Newer guest:** `./dev.sh --rebuild` implies `--vm` and needs `SATURN_IMAGE`
  to name a published candidate image. It runs the launcher's `down`, `update`
  and `up`.

See [isolation boundaries](selfhost/ISOLATION.md) before choosing a mode.

## Develop

The three Cargo roots build independently. Run `cargo test` in the relevant
root; see [testing standards](TESTING.md) for coverage requirements.

| Root | Contents |
| --- | --- |
| `.` | Web client, app server, launcher and supervisor |
| [`saturn/`](saturn/) | Agent runtime, tools, storage and API |
| [`harness/`](harness/) | Scripted provider, HTTP/SSE client tests, load benchmark |

Use `python3 scripts/check.py plan --base origin/main` to see which checks
apply to your changes. [CONTRIBUTING.md](CONTRIBUTING.md) has the full checks and
the pull request flow.

## Feedback

- Bugs, ideas and questions: please
  [open an issue](https://github.com/Zer0dot/saturn/issues) first.
- Anything that doesn't fit an issue: z@zer0dot.xyz or
  [@zer0dots on Twitter](https://x.com/zer0dots).
- Vulnerabilities: [report them privately](SECURITY.md).

## License

[MIT](LICENSE). Release packages and the container image also bundle third-party
components under their own licenses. Each release's notes list the packages'
components with their sources, and each package includes their license notices.
The image keeps them in `/usr/share/licenses/saturn`, and those of its Ubuntu and
Node.js packages in `/usr/share/doc`. The web client uses icons from
[other projects](docs/icon-credits.md).

Saturn is an independent project, not affiliated with the AI providers and services
it connects to.
