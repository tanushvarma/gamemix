# gamemix

Realtime processing of a competitive FPS game's stereo output that turns down self sounds while preserving enemy sounds and their direction cues.

## Sounds

**Self sounds**:
Sounds produced by the player's character (its gunshots, footsteps, reloads), rendered close and centred in the stereo image.
_Avoid_: own sounds, local sounds, player sounds

**Enemy sounds**:
Sounds produced by other players, carrying the direction cues (ILD/ITD) the player relies on to locate them.
_Avoid_: opponent sounds, remote sounds, target sounds

## Audio path

**Capture layer**:
The part of the system that obtains the game's output audio from the OS (VB-CABLE endpoint or WASAPI process loopback), behind the `CaptureSource` trait.
_Avoid_: input, recorder, hook

**Render layer**:
The part of the system that plays processed audio to the physical headset, behind the `RenderSink` trait.
_Avoid_: output device, playback, sink layer

**Stage**:
One unit of DSP in the processing path, implementing the `AudioStage` contract (prepare, process in place, constant latency, reset).
_Avoid_: filter, effect, plugin, node

**Chain**:
The fixed, ordered list of stages that the audio passes through, with a latency-compensated bypass; its latency is the sum of its stages'.
_Avoid_: pipeline, graph, rack

**Duck**:
A temporary gain reduction applied identically to L and R while a self sound is detected.
_Avoid_: suppress, mute, attenuate (as a noun for this action)

## Evaluation

**Shadow-gain attribution**:
Scoring method that records the per-sample gain the chain applied to a mix and applies that same gain to the mix's isolated stems, so the effect on self and enemy sounds can be measured separately.
_Avoid_: gain replay, oracle gain

**dSER**:
Change in enemy-to-self level ratio caused by the chain, `dSER = enemy_gain_dB - self_gain_dB`; positive is an improvement (self sounds turned down more than enemy sounds).
_Avoid_: delta SNR, SIR improvement

**Isolated regime**:
Evaluation condition in which an enemy sound occurs while no self sound is active; the enemy must pass with negligible loss and intact direction cues.
_Avoid_: quiet regime, non-overlap

**Overlap regime**:
Evaluation condition in which an enemy sound coincides with an active self sound; judged by dSER.
_Avoid_: simultaneous regime, collision

**Milestone 0**:
The go/no-go latency measurement of each capture route on the target Windows 11 PC; its result gates the latency budget and Phase 2. Mac-only DSP work may proceed before it (plan, "Order change").
_Avoid_: latency test, M0 spike

## Data

**Corpus**:
The private set of labelled game-audio recordings (self-only, enemy-only, ambient-only and VoIP-only stems) used for tuning and evaluation; never stored in this repository.
_Avoid_: dataset, recordings, samples

**Dev split**:
The part of the corpus used for tuning and iteration.
_Avoid_: train set, tuning set, validation set

**Held-out split**:
The frozen part of the corpus, disjoint from the dev split by map, surface, weapon and recording take, used only for logged final evaluations.
_Avoid_: test set, eval set, holdout
