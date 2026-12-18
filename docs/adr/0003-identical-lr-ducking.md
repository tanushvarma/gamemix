# Every gain is applied identically to L and R; M/S is sidechain-only

All gain stages in the chain, including the self-sound ducker, multiply the left and right channels by the same per-sample gain. Mid/side ratio, L/R correlation and transient detection are used only as a sidechain to decide when and how much to duck. This preserves enemy direction cues (ILD/ITD) exactly by construction.

## Considered Options

- **Attenuating the mid channel only**: an obvious way to target centred self sounds, but it changes inter-channel level and can phase-invert a lateral enemy overlapping a self transient (e.g. a 90 deg enemy with 12 dB ILD under a -10 dB mid cut flips one channel's sign). That destroys the cues the product exists to keep. Rejected.

## Consequences

- An enemy sound that overlaps a self transient is ducked along with it. Success is therefore judged in two regimes: isolated enemies must lose <= 1 dB with intact cues; in the overlap regime dSER = enemy_gain_dB - self_gain_dB must be positive (self sounds turned down more than enemy sounds).
- Duck depth is capped, with ~0.5 ms attack and 25-50 ms release, to limit how much overlapping enemy audio is lost.
