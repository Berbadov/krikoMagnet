# Kriko Magnet

Kriko Magnet is the product-knowledge service of the Kriko browser extension. It searches a registry of trusted sites without a search-engine API. It obeys robots.txt, extracts the page text and ranks the pages.

## Install

1. Install Rust 1.85 or later.
2. Install Bun 1.x. The evaluation scripts need Bun. The program does not.
3. Build the program in the repo root.

   ```bash
   cargo build --release
   ```

   The program is `target/release/magnet`. On Windows, it is `target\release\magnet.exe`.

4. Build the site index. The command is slow. It writes `data/site_index.sqlite`.

   ```bash
   ./target/release/magnet index build
   ```

5. Download the Tranco top 100k list. The command writes `data/tranco_top100k.txt`. Without this file, the ranker has no Tranco rank data.

   ```bash
   ./target/release/magnet tranco
   ```

## Run

Run all commands from the repo root. The program reads `registry.yaml` and writes its databases to `data/` in the current folder. `magnet know` reads `registry.knowledge.yaml` and writes its index to `data/knowledge_index.sqlite`.

### Commands

| Command | Action |
|---|---|
| `magnet search <query> [-k 5] [--no-fetch]` | Search the consumer registry. Print the result as JSON. |
| `magnet know <query> [-k 5] [--no-fetch]` | Search the knowledge registry. Print the result as JSON. |
| `magnet fetch <url>` | Fetch one page. Print the extracted text as JSON. |
| `magnet serve [--host H] [--port P] [--budget-ms MS] [--refresh-mins N]` | Start the HTTP server. |
| `magnet mcp [--budget-ms 15000]` | Start the MCP server on stdio. |
| `magnet index <build\|refresh\|stats>` | Build, refresh or show the site index. |
| `magnet health [--probe]` | Print the health report. |
| `magnet calibrate` | Calculate the source baselines from the fetch cache. |
| `magnet measure <url...>` | Estimate the source quality of one host from sample URLs. |
| `magnet scout <domain...> [--sample 8] [--promote [--apply]]` | Check candidate domains for the registry. |
| `magnet tranco` | Download the Tranco top 100k list. |
| `magnet prune [--vacuum]` | Prune the caches and the learned data. |
| `magnet learn <file.ndjson> \| --export \| --stats` | Ingest, export or count learned signals. |

`magnet scout --promote` writes the changes to `registry.pending.yaml`. Add `--apply` to write to `registry.yaml`.

Example:

```bash
./target/release/magnet search "lg c1 burn in" -k 5
```

### HTTP server

`magnet serve` listens on `127.0.0.1:8000`. Send each token as `Authorization: Bearer <token>`.

| Method and route | Token | Action |
|---|---|---|
| `GET /health` | None. `?probe=true` needs the API token. | Return the health report. |
| `POST /search` | API token | Search. |
| `POST /fetch` | API token | Fetch one page. |
| `GET /metrics` | API token | Return Prometheus metrics. |
| `POST /cache/clear-queries` | Admin token | Clear the query cache. |
| `POST /learn` | Admin token | Ingest learned signals. |
| `GET /learn/stats` | Admin token | Return learned totals. |

- If `MAGNET_API_TOKEN` is not set, the routes that need the API token are open.
- If `MAGNET_ADMIN_TOKEN` is not set, the admin routes return `404`.
- `POST /search` takes `query` (1 to 512 characters), `k` (1 to 20, default 3), `fetch` (default `true`), `budget_ms`, `prefer_domains`, `avoid_domains` and `lang`.
- `POST /fetch` takes `url` and `max_chars` (default 8000, maximum 100000).
- Each search response has the fields `sufficient`, `confidence` and `reason`. `sufficient` is `false` when no usable result matches the query terms.

Example:

```bash
curl -X POST http://127.0.0.1:8000/search \
  -H "Content-Type: application/json" \
  -d '{"query": "lg c1 burn in", "k": 5}'
```

### MCP server

`magnet mcp` serves these tools on stdio.

| Tool | Arguments |
|---|---|
| `magnet_search` | `query` (required), `k` (1 to 10, default 5), `lang` (`en` or `tr`), `fetch`, `include_text`, `prefer_domains`, `avoid_domains` |
| `magnet_knowledge_search` | Same arguments as `magnet_search`. Searches the knowledge registry. |
| `magnet_fetch` | `url` (required), `max_chars` (default 8000, maximum 40000) |
| `magnet_health` | `probe` |

### Environment variables

| Variable | Default | Purpose |
|---|---|---|
| `MAGNET_API_TOKEN` | not set | Token for the API routes. Set it when other hosts can reach the port. |
| `MAGNET_ADMIN_TOKEN` | not set | Token for the admin routes. |
| `MAGNET_HOST`, `MAGNET_PORT` | `127.0.0.1`, `8000` | Address of `serve`. `--host` and `--port` override them. |
| `MAGNET_RATE_PER_MIN`, `MAGNET_RATE_BURST` | `60`, `20` | Rate limit for each client IP address. `0` for the first value turns the limit off. |
| `MAGNET_MAX_BODY_BYTES` | `16384` | Maximum request body size. |
| `MAGNET_FETCH_CACHE_TTL_HOURS` | `168` | Maximum age of a fetch-cache entry. |
| `MAGNET_FETCH_CACHE_MAX_MB` | `512` | Maximum size of the fetch cache. |
| `MAGNET_PRUNE_MINS` | `60` | Minutes between cache pruning runs in `serve` and `mcp`. `0` prunes at start only. |
| `MAGNET_DB_READERS` | `4` | SQLite connections for the site index. |
| `MAGNET_MCP_CONCURRENCY` | `4` | Maximum parallel `magnet_search` calls in `magnet mcp`. |
| `MAGNET_LOG` | `info` | Log level: `off`, `error`, `info` or `debug`. `KRIKO_LOG` is the fallback. |
| `KRIKO_PAGE_BUDGET_MS` | `0` | Page-fetch budget of `serve`. `--budget-ms` overrides it. |
| `KRIKO_REFRESH_MINUTES` | `0` | Minutes between site index refreshes in `serve`. `--refresh-mins` overrides it. |
| `MAGNET_LEARN_MIN_COUNT` | `3` | Minimum count that a learned row needs before the program uses it. |
| `MAGNET_LEARN_RETENTION_DAYS` | `180` | Age after which learned rows are deleted. |
| `MAGNET_LEARN_HALF_LIFE_DAYS` | `90` | Half-life of learned counts. |
| `MAGNET_LEARN_RANKING` | `on` | `off`, `0`, `false` or `no` turns off learned ranking. |
| `MAGNET_LEARN_SCOUT_MIN_USEFUL` | `10` | Useful count that adds an unknown domain to the scout queue. |
| `MAGNET_KNOWLEDGE_REGISTRY` | `registry.knowledge.yaml` | Registry file for `magnet know` and `magnet_knowledge_search`. |
| `MAGNET_KNOWLEDGE_INDEX` | `data/knowledge_index.sqlite` | Site index database for the knowledge registry. |

Magnet learns about products and sources. It does not store data about people. Read [PRIVACY.md](PRIVACY.md).

## Test

1. Run the unit tests and the privacy test.

   ```bash
   cargo test
   ```

2. Build the release program. Then run the evaluation. It sends live requests and reads `data/site_index.sqlite`.

   ```bash
   cargo build --release
   bun run eval
   ```

   Use `bun run eval:fresh` to delete the evaluation caches first. Run `bun run eval:knowledge` to test the knowledge registry.

## Release build (manual)

1. Run the tests.

   ```bash
   cargo test
   ```

2. Build the release program.

   ```bash
   cargo build --release --locked
   ```

3. Build the Docker image.

   ```bash
   docker build -t kriko-magnet .
   ```

4. Create the data volume.

   ```bash
   docker volume create magnet-data
   ```

5. Download the Tranco list into the volume.

   ```bash
   docker run --rm -v magnet-data:/app/data kriko-magnet tranco
   ```

6. Build the site index in the volume. The command is slow.

   ```bash
   docker run --rm -v magnet-data:/app/data kriko-magnet index build
   ```

7. Start the container. Replace the two token values.

   ```bash
   docker run -d --name magnet -p 127.0.0.1:8000:8000 -v magnet-data:/app/data \
     -e MAGNET_API_TOKEN=<api-token> -e MAGNET_ADMIN_TOKEN=<admin-token> \
     kriko-magnet serve --budget-ms 15000 --refresh-mins 720
   ```

The image runs as user ID 10001. It keeps all state in the `/app/data` volume. It sets `MAGNET_HOST` to `0.0.0.0`.

## Folder layout

| Folder | Content |
|---|---|
| `src/` | Rust source of the `magnet` program. |
| `tests/` | Integration test `privacy.rs`. |
| `eval/` | Evaluation script `eval.ts`. Query files `queries.jsonl`, `car_queries.jsonl` (car faults) and `knowledge_queries.jsonl`. Relevance file `open_qrels.jsonl`. |
| `agent/` | Python prototype that pairs a small language model with Magnet. Includes benchmark scripts and `setup.sh`. |
| `registry.knowledge.yaml` | Knowledge-work sites for `magnet know` and `magnet_knowledge_search`. |
