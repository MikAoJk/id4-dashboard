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
Choose Firefox with `VW_BROWSER=firefox cargo run`; no geckodriver is needed.
Any modern browser can display the dashboard. Stop the server with Ctrl+C.

## Important notes

- Read-only: no vehicle commands are sent.
- Measurements may be old. Refreshing does not force the car to send new data.
- The health summary uses reported warnings and service intervals, not a full
  vehicle diagnostic.
- The session cookie is stored in plaintext at `/tmp/id4/vw-connect-no.cookie`,
  with owner-only access and no keyring. Never share or commit it.
  Sign in again if the session expires or `/tmp` is cleared.
- Keep the dashboard local; do not expose it publicly.

## Project layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | Local server |
| `src/vw/` | VW login and data |
| `web/*.html` | HTML pages |
| `web/assets/` | JavaScript, CSS, and image |

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Include browser tests (Chrome/Chromium and Firefox installed):
`cargo test -- --include-ignored`.

Private project; not affiliated with or endorsed by Volkswagen.
