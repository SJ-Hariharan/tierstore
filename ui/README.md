Static desktop control UI for the local tierstore daemon.
Serve these files from the daemon root; no build step or network access is needed.
The UI expects the API contract in `docs/ARCHITECTURE.md`.
Open the daemon-provided link containing `#token=...` to authenticate.
The token is kept in session storage and removed from the address bar.
Navigation uses URL hashes; API requests use the current origin.
