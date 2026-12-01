# ADR-0023: Straum tells an agent how to ask it at /llms.txt

Status: Accepted 2026-11-30

## Context

Agents write specs (ADR-0004), and they also send asks. An agent that
meets a running Straum knows only its URL. The guide's `llms.txt` lists
the pages of the guide (ADR-0014), but it cannot know the views, keys
and widths of one Straum. `GET /views` and `GET /openapi.json` give
those facts, but the agent must first know that they exist. Straum
serves no HTML, so `GET /` gave 404 to each client.

## Decision

`GET /llms.txt` gives markdown in a `text/plain` body. The name is the
name of the guide's agent index, so an agent that knows one finds the
other. Straum writes the text from `App::held`, the data of `GET
/views`, at each request. The text holds the rules of an ask in short,
the shapes of an answer and an error, and the endpoints. Then it gives
each view as `GET /views` prints it, with one example ask. The example
asks for every measure over each bucket that the view holds. It names no
key, so its answer is one row, and it reads no width before its horizon.
A test sends each example as an ask, so an example that does not fit its
view fails. The text links to the guide for each rule and does not
repeat it (ADR-0014). Until every table is loaded, the route gives 503,
as `GET /views` does.

`GET /` gives the same text as `text/markdown` to a request whose
`Accept` prefers markdown to HTML. Straum reads the weight (`q`) of
`text/markdown` and of `text/html` from the most specific media range
that matches each: the type, then `text/*`, then `*/*`. Markdown wins
when its weight is more than the weight of HTML. At the same weight, the
range that the list gives first wins. `*/*` or `text/*` alone gives the
two types one range, so markdown does not win. A weight of 0, or a `q`
that is not a number from 0 to 1, refuses markdown. Each other `GET /`
gets 404, as before. Each reply on `/` carries `Vary: Accept`, because
the reply depends on `Accept`. Each reply that is not 404 carries
`Link: </llms.txt>; rel="alternate"; type="text/markdown"`.

Straum does not read `User-Agent`. A reply that changes with
`User-Agent` is cloaking: one URL gives different content to different
clients, and a cache cannot know it. In Straum, one URL with the same
`Accept` always gets the same content. A client can also send any
`User-Agent`, and the names of agents change.

The health listener serves neither route. A probe needs only `/livez`,
`/readyz` and `/status`.

Straum does not take these alternatives:

- HTML wins each tie, whatever the order. Then a request with `Accept:
  text/markdown, text/html` gets 404 at `/`.
- A markdown file of each guide page beside its HTML. mdBook cannot
  write it (ADR-0014), and it cannot know the views of one Straum.

## Consequences

- An agent needs only the URL. One request gives it the views and an
  ask that each view answers.
- A test sends each example ask, so a change of the spec rules cannot
  make an example go stale without a failed test.
- Each client that reaches the port can read the view names, as with
  `GET /views` (ADR-0011).
- The text is prose, so ASD-STE100 applies to it (ADR-0020). Its layout
  can change, as for each text reply (ADR-0011).
- `GET /llms.txt` and the markdown of `GET /` each take a turn, as
  `GET /views` does. So a busy Straum gives them 503.
- The links go to the published guide. It tells the newest release,
  which is not always the release that serves the text.
