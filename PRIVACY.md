# Privacy

Kriko Magnet learns about **products and sources**. It never learns about **people**.

## What Magnet learns

Magnet stores anonymous aggregate counts. Each count shows how often a page was useful, unhelpful or served for a product.

- The table `learned_urls` holds these counts for each product.
- The table `domain_stats` holds the totals for each domain.
- Each row has the day on which Magnet last saw it.

A count has no effect until it reaches `MAGNET_LEARN_MIN_COUNT`. This value is k. The default is 3.
Counts halve every 90 days. Magnet deletes rows that are older than 180 days.
The file `src/learn.rs` contains the rules for learning.

## What Magnet never stores

Magnet never stores these items:

- people, user IDs, accounts, devices, install IDs, advertising IDs, cookies or sessions;
- IP addresses;
- timestamps that are finer than one day, in learned data;
- free-text queries, in learned data;
- per-request hints (`prefer_domains`, `avoid_domains`, `lang`);
- URLs that have query strings, fragments, or personal or transactional paths (accounts, carts, orders, payments, tracking, tokens).

A hint changes one response only. Magnet never writes a hint to a table, a cache key or a log line.

Magnet rejects a submitted item completely when the item has an unknown field. Examples of unknown fields are `user_id`, `device`, `ip`, `email` and `session`.

## Personalisation

Magnet is designed so that per-user preferences stay on the device of the user. The device sends them as temporary hints with each search.
Magnet keeps no profile on its server.

## No targeted ads

Learned data describes products and sources only. No one can join learned data to a person.

- Do not sell learned data.
- Do not share learned data for advertising.
- Do not use learned data for ad targeting or profiling.
