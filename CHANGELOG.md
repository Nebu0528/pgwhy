# Changelog

## 0.2.0 (2026-12-31)

- New `pgwhy index` command: tests whether an index would speed up a query, without keeping it.
- Running without a database now says to set `DATABASE_URL`.

## 0.1.3 (2026-12-29)

- Percentages no longer add up to more than 100% when a step runs millions of times.
- Better hints for `LIKE '%...%'` searches, repeated subqueries and big joins.

## 0.1.2 (2026-12-29)

- `why` now shows the estimated plan and a probable cause when a query times out.

## 0.1.1 (2026-12-29)

- Names and errors from the database can no longer send control codes to your terminal.
- Fixed a crash when the output is piped into something that closes early, like `head`.
- Queries can come from another command, as in `pgwhy why <(cat slow.sql)`.
- Fixed very deeply nested queries failing with a JSON error.

## 0.1.0 (2026-12-29)

First version.

- `pgwhy why` shows where a query spends its time and what looks wrong.
- `pgwhy diff` compares two versions of a query.
