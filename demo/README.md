# Automata demo

The Cloudflare Worker serves the dashboard from `ui/` and answers API reads with sample data. The demo requires neither runtime credentials nor environment variables.

From the repository root, prepare the dashboard assets and start Wrangler:

```sh
node demo/prepare.mjs
npx wrangler dev --config demo/wrangler.toml
```

After signing in to Wrangler, publish the current build:

```sh
node demo/prepare.mjs
npx wrangler deploy --config demo/wrangler.toml
```
