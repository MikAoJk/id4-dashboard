# ID.4 Dashboard

A local Volkswagen ID.4 dashboard with a Norwegian interface.
Shows battery, range, charging, mileage, and a basic health summary using
[Norwegian myVolkswagen](https://www.volkswagen.no/no/min-volkswagen/myvolkswagen.html)
and VW Connect.

## Quick start

You need Linux/macOS with a desktop, a recent [Rust toolchain](https://rustup.rs/),
Chrome/Chromium or a recent Firefox, and a Volkswagen account with your car linked
to myVolkswagen.

```sh
cargo run
```

Open <http://127.0.0.1:8080> and click **Logg inn hos Volkswagen**.
Finish signing in through the separate browser window. Data loads automatically
and refreshes every 10 minutes while the dashboard is visible.

## Environment variables

| Variable | Default | Description |
| --- | --- | --- |
| `ID4_PORT` | `8080` | Local dashboard port on `127.0.0.1`. Use an integer from `1` to `65535`. |
| `VW_BROWSER` | Auto-detected | Browser executable for Volkswagen sign-in. Use a name on `PATH` (for example, `firefox`) or an absolute path. If unset, the dashboard looks for Chrome/Chromium first, then Firefox. |
| `VW_USERNAME` | Unset | Volkswagen ID email address. Set together with `VW_PASSWORD` to enable automatic sign-in on startup. |
| `VW_PASSWORD` | Unset | Volkswagen ID password. Set together with `VW_USERNAME` to enable automatic sign-in on startup. Supply it through your launcher or a secret manager; don't put it on the command line or commit it. |

Set these variables in the environment of the dashboard process before running
`cargo run`. 


## Development commands

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
