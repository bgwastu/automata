# Automata demo

The Cloudflare Worker serves the dashboard from `ui/` and answers API reads with sample data. The demo requires neither runtime credentials nor environment variables.

From the repository root, prepare the dashboard assets and start Wrangler:

```sh
node demo/prepare.mjs
npx wrangler dev --config demo/wrangler.toml
```

Each release tag deploys the demo through `.github/workflows/demo.yml`, which can also be run by hand from the Actions tab. It needs a `CLOUDFLARE_API_TOKEN` secret with the Workers Scripts: Edit permission and a `CLOUDFLARE_ACCOUNT_ID` variable.

To publish from your machine instead, sign in to Wrangler and run:

```sh
node demo/prepare.mjs
npx wrangler deploy --config demo/wrangler.toml
```
