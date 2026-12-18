# apps/web — clean client

Dependency-free static page (plain HTML/CSS/JS, no build step, no npm) — the
"clean client" option of the Step-1 scaffold. Talks directly to the `0x api`.

## Run (dev)

```bash
cd apps/web
python3 -m http.server 3000
# then set 0X_CORS_ORIGIN=http://localhost:3000 on the api
```

In production serve it behind the same origin as the api (or any static host)
and leave `0X_CORS_ORIGIN` empty — same-origin requests need no CORS.

Session tokens are kept in `localStorage` (`0x:order:<uuid>`); the presigned
download link is never stored — it is minted fresh on every status check and
lives at most 300 seconds.
