# Pricing

Hosts set every price. There is no FRACT price feed and no platform fee.

## Rate cards

A card belongs to a GPU (or to CPU-only jobs) and can hold any of:

```sh
fract host gpu 0 price --per-minute 0.05 --denomination AUD
fract host gpu 0 price --hourly 2 --daily 36 --weekly 200
fract host gpu 0 price --fixed-job 5
fract host gpu 0 price --min-duration 10m --min-payment 0.50
fract host gpu 0 price --discount 24h=10 --discount 72h=20
fract host gpu 0 price --schedule "sat,sun 00:00-24:00=150"
fract host gpu 0 price --demand-max 150
```

Naming any of `--per-minute`, `--hourly`, `--daily`, `--weekly` or `--fixed-job` replaces the whole set of prices. Percentages apply to the base price: a schedule of `150` is half again.

Jobs are billed by the second of running time. A fixed price falls due only when the job succeeds, half of it paid up front. For an interactive inference session the whole price is due at the start, since the replies arrive as it runs.

## Fiat or coin

`--denomination AUD` (or USD, EUR, ...) keeps your price stable in that currency; the amount of coin moves with the market. `--denomination SOL` fixes the coin amount. `fract host gpu 0 auto-adjust disable --asset SOL` turns a fiat price into today's coin price.

A quote locks the rate for its lifetime (5 minutes by default) and for the job it creates.

`fract host pricing` shows one hour of each card in each currency you accept, and where the rate came from.

## Exchange rates

Settings are under `[fx]` in `host.toml`:

| Setting | Meaning | Default |
|---|---|---|
| `sources` | Tried in this order | coinbase, kraken, coingecko |
| `strategy` | `median` of all that answer, or `priority` (first that answers) | median |
| `update_interval` | How long a rate is reused | 60s |
| `max_source_deviation_percent` | Sources further apart than this are rejected | 3 |
| `max_change_percent` | A sudden jump beyond this is refused | 25 |
| `manual` | Your own rates, used instead of any source | empty |
| `min_rate` | Never price a coin below this | empty |

A custom source is written `https://url#/json/pointer`.

Not every pair has several sources. When last checked, XMR priced in AUD was available only from CoinGecko, which limits anonymous requests; price in USD (Kraken also has it) or set a manual rate. If no rate can be had, the host declines to quote rather than guess.
