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

Optional settings: `ID4_PORT` (default `8080`) and `VW_BROWSER` (browser executable).
Choose Firefox with `VW_BROWSER=firefox cargo run`


## Development commands

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
