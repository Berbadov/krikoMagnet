# Coding benchmark: GitChameleon 2.0 (version-pinned Python APIs)

Problems scored by every system: **100**. pass@1 means the hidden test passes, with greedy decoding and thinking off. 95% bootstrap CIs.

| System | pass@1 | 95% CI | Δ vs 3B no docs (paired) | median wall s | median TTFT s | prompt tokens |
|---|---|---|---|---|---|---|
| Granite 4.2 3B, no docs | 34.0% | 25%–43% | – | 16.8 | 1.8 | 161 |
| 3B + Magnet docs (prompt text) | 31.0% | 22%–40% | -3.0% [-13%, +7%] | 66.0 | 14.3 | 1128 |
| 3B + Magnet docs (KV-cache injection) | 34.0% | 25%–43% | +0.0% [-10%, +9%] | 39.8 | 16.1 | 156 |
| **3B + Magnet docs + API check & repair** | 34.0% | 25%–43% | +0.0% [-11%, +10%] | 33.6 | 14.3 | 1128 |
| 3B + benchmark's own doc pages (oracle) | 31.0% | 22%–40% | -3.0% [-13%, +7%] | 41.0 | 14.1 | 1068 |

## KV-cache injection vs prompt text (same retrieved chunks, same tokens)

| | Prompt text | KV injection |
|---|---|---|
| pass@1 | 31.0% | 34.0% |
| tokens run through the layers before the 1st output token (mean) | 1128 | 156 |
| time to first token, median: cold (chunks new to the cache) | 14.3 s | 16.1 s |
| time to first token, median: warm (chunks already cached) | (same as cold) | 2.4 s |
| storage per context token | ~4 bytes of text | 82 KB of K/V |

Same pass/fail on 85/100 problems (both pass 25; only KV passes 9; only text passes 6). Identical generated code on 14/100.

## API check & repair (agent)

The checker imports the code's API references in the installed library version (never the hidden test). It flagged 27/100 drafts. After one repair round, 4 of those pass: 3 turned from fail to pass, and 0 turned from pass to fail.

Examples of findings:

* SyntaxError: expected an indented block after function definition on line 8 (<unknown>, line 10)
* `scipy.signal.windows.lanczos` does not exist in this installed version
* `flask.send_file()` has no keyword argument `filename` in this version; its signature is send_file(path_or_file, mimetype=None, as_attachment=False, download_name=None, attachment_filename=None, conditional=True, etag=Tr
* `flask.send_file()` has no keyword argument `filename` in this version; its signature is send_file(path_or_file: 'os.PathLike | str | t.BinaryIO', mimetype: 'str | None' = None, as_attachment: 'bool' = False, download_na
* SyntaxError: expected an indented block after function definition on line 13 (<unknown>, line 14)

## By library

| library | n | Granite 4.2 3B, no docs | 3B + Magnet docs (prompt text) | 3B + Magnet docs (KV-cache injection) | 3B + Magnet docs + API check & repair | 3B + benchmark's own doc pages (oracle) |
|---|---|---|---|---|---|---|
| scipy | 17 | 18% | 24% | 29% | 24% | 24% |
| librosa | 15 | 0% | 20% | 7% | 27% | 7% |
| sympy | 13 | 62% | 38% | 31% | 38% | 54% |
| falcon | 9 | 22% | 22% | 33% | 22% | 44% |
| flask | 9 | 44% | 11% | 22% | 33% | 22% |
| numpy | 6 | 100% | 67% | 100% | 67% | 83% |
| scikit-learn | 5 | 40% | 60% | 80% | 60% | 60% |
| pandas | 4 | 25% | 25% | 50% | 25% | 25% |
| pytest | 4 | 75% | 50% | 25% | 50% | 25% |
| networkx | 4 | 50% | 75% | 50% | 75% | 50% |
| tornado | 3 | 0% | 67% | 67% | 67% | 33% |
| seaborn | 3 | 33% | 0% | 0% | 0% | 0% |
| matplotlib | 2 | 50% | 50% | 50% | 50% | 0% |
| jinja2 | 2 | 0% | 0% | 0% | 0% | 0% |
| nltk | 2 | 0% | 0% | 0% | 0% | 0% |
| pillow | 2 | 50% | 0% | 50% | 0% | 0% |

## By type of API change

| type_of_change | n | Granite 4.2 3B, no docs | 3B + Magnet docs (prompt text) | 3B + Magnet docs (KV-cache injection) | 3B + Magnet docs + API check & repair | 3B + benchmark's own doc pages (oracle) |
|---|---|---|---|---|---|---|
| new func/method/class | 17 | 41% | 29% | 35% | 29% | 41% |
| name change | 14 | 29% | 29% | 29% | 29% | 7% |
| new feature | 14 | 7% | 7% | 7% | 14% | 0% |
| argument or attribute change | 14 | 21% | 14% | 21% | 29% | 21% |
| argument change | 12 | 50% | 50% | 50% | 50% | 50% |
| deprecation | 6 | 83% | 50% | 83% | 50% | 67% |
| breaking change | 6 | 67% | 33% | 17% | 33% | 50% |
| output behaviour | 5 | 20% | 20% | 40% | 20% | 20% |
| output change | 4 | 0% | 25% | 25% | 25% | 25% |
| behaviour | 2 | 0% | 100% | 50% | 100% | 50% |
| output behavior | 2 | 50% | 100% | 100% | 100% | 100% |
| other library or new feature | 2 | 50% | 50% | 50% | 50% | 50% |
| New feature or additional dependency based change | 1 | 0% | 0% | 0% | 0% | 0% |
| name change (attribute) | 1 | 100% | 100% | 100% | 100% | 100% |

## Retrieval

* Magnet queries per problem: 3.6. Retrieval time median 27.9s, p90 39.1s (polite fetching, ≥1 s per host; cached afterwards).
* Retrieved a page with the same filename as one of the benchmark's own doc links: 62/100. This is a loose proxy: different versions and pages can hold the same API.
