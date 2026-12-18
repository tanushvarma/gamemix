# Game-audio corpus lives in a private repo; never in this one

Recordings of CS2 audio used for tuning and evaluation live in a separate private Git LFS repository. This public repository never contains game audio or recordings: its tests and CI synthesize every signal they use. Game audio is third-party content we cannot redistribute, and keeping it out also keeps the held-out evaluation set out of reach of anything that reads this repo.

## Consequences

- No external agent or third-party service is given access to the corpus repo; tuning and the locked held-out evaluation are run locally.
- To prevent leakage, the corpus is split by map, surface, weapon and recording take/session before any synthetic mixes are generated; azimuth strata appear in both splits. The held-out split is frozen and every evaluation against it is logged. A small loudness-matched real-match ABX set complements the synthetic mixes.
