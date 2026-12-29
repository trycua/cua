from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING, Optional

if TYPE_CHECKING:
    from tinker import SamplingClient, TrainingClient
    import tinker.types as tt

    from .traces import Episode

from tinker_cookbook import renderers

# ---------------------------------------------------------------------------
# Configuration
# ---------------------------------------------------------------------------


@dataclass
class GRPOConfig:
    # Discount factor (kept for compatibility; not used with trajectory-level rewards).
    gamma: float = 1.0
    # AdamW hyperparameters.
    learning_rate: float = 1e-5
    beta1: float = 0.9
    beta2: float = 0.95
    eps: float = 1e-8
    # PPO clip thresholds (kept for potential future clipped variants).
    clip_low: float = 0.8
    clip_high: float = 1.2
    # Maximum number of recent images to keep per trajectory message.
    max_images: int = 3


# ---------------------------------------------------------------------------
# Advantage estimation (GRPO-style: trajectory-level, group-relative)
# ---------------------------------------------------------------------------


def _group_episodes_by_task(episodes: list["Episode"]) -> dict[str, list["Episode"]]:
    """Group episodes by their task_description (the 'task' that was rolled out)."""
    groups: dict[str, list["Episode"]] = {}
    for ep in episodes:
        groups.setdefault(ep.task_description, []).append(ep)
    return groups


def _trajectory_advantage(
    episode: "Episode",
    task_episodes: list["Episode"],
) -> float:
    """GRPO-style advantage: reward - mean(rewards across trajectories for this task)."""
    mean_reward = sum(e.terminal_reward for e in task_episodes) / len(task_episodes)
    return episode.terminal_reward - mean_reward


# ---------------------------------------------------------------------------
# Message construction (latest N images from trajectory)
# ---------------------------------------------------------------------------


def _retained_steps(episode: "Episode", max_images: int = 3) -> list:
    """Return the latest ``max_images`` steps that have a screenshot."""
    steps = [s for s in episode.steps if s.screenshot is not None]
    if len(steps) > max_images:
        steps = steps[-max_images:]
    return steps


def _build_messages_up_to_obs(
    episode: "Episode",
    steps: list,
    up_to: int,
) -> list[dict]:
    """Build messages including obs+actions for steps[:up_to] and only the
    observation (screenshot) at steps[up_to].  The action at ``up_to`` is
    excluded — it becomes the training target.
    """
    content: list[dict] = [{"type": "text", "text": episode.task_description}]
    for k, step in enumerate(steps):
        if k < up_to:
            content.append({"type": "image", "image": step.screenshot.convert("RGB")})
            content.append({"type": "text", "text": step.action_text})
        elif k == up_to:
            content.append({"type": "image", "image": step.screenshot.convert("RGB")})
            break
    return [{"role": "user", "content": content}]


# ---------------------------------------------------------------------------
# Datum construction (multi-turn, per-token masking)
# ---------------------------------------------------------------------------


def _build_datum(
    model_input: "tt.ModelInput",
    target_tokens: list[int],
    ref_logprobs: list[float],
    advantages: list[float],
) -> Optional["tt.Datum"]:
    """Assemble a single Tinker Datum for one step.

    Unlike the single-action variant, this accepts pre-computed per-token
    arrays so that callers can mask observation tokens (advantage = 0) and
    only train on action tokens.

    All four arrays must have the same length (``model_input.length``).
    """
    import tinker.types as tt
    import torch
    from tinker.types.tensor_data import TensorData

    if not any(a != 0.0 for a in advantages):
        return None

    assert model_input.length == len(target_tokens) == len(ref_logprobs) == len(advantages), (
        f"model_input.length: {model_input.length}, "
        f"len(target_tokens): {len(target_tokens)}, "
        f"len(ref_logprobs): {len(ref_logprobs)}, "
        f"len(advantages): {len(advantages)}"
    )

    return tt.Datum(
        model_input=model_input,
        loss_fn_inputs={
            "target_tokens": TensorData.from_torch(torch.tensor(target_tokens)),
            "logprobs": TensorData.from_torch(torch.tensor(ref_logprobs)),
            "advantages": TensorData.from_torch(torch.tensor(advantages)),
        },
    )


# ---------------------------------------------------------------------------
# Batch construction (GRPO: trajectory-level, group-relative advantage)
# ---------------------------------------------------------------------------


def build_batch(
    renderer: "renderers.Renderer",
    episodes: list["Episode"],
    sampling_client: "SamplingClient",
    tokenizer,
    gamma: float = 1.0,
    max_images: int = 3,
) -> list["tt.Datum"]:
    """Convert episodes into a training batch (GRPO-style, multi-turn).

    For each task, episodes are grouped and advantage is computed as:
        advantage = episode.terminal_reward - mean(task_rewards)

    One datum is produced per retained step: the prompt the model saw at that step
    (task, earlier screenshots and actions, current screenshot) followed by the
    step's action tokens. Prompt tokens are masked (advantage = 0).
    """
    import tinker.types as tt

    # --- Phase 1: submit the reference logprob requests ---
    # Entries are (prompt length, model input, action ids, advantage, future).
    pending: list[tuple] = []

    for task_episodes in _group_episodes_by_task(episodes).values():
        for ep in task_episodes:
            advantage = _trajectory_advantage(ep, task_episodes)
            if advantage == 0.0:
                continue

            steps = _retained_steps(ep, max_images=max_images)
            for k, step in enumerate(steps):
                action_ids = list(tokenizer.encode(step.action_text, add_special_tokens=False))
                if not action_ids:
                    continue
                prompt = renderer.build_generation_prompt(_build_messages_up_to_obs(ep, steps, k))
                future = sampling_client.compute_logprobs(
                    prompt.append(tt.EncodedTextChunk(tokens=action_ids)),
                    prompt_logprobs_last_n=len(action_ids),
                )
                # Position i predicts token i+1, so the last action token is only a target.
                model_input = prompt
                if len(action_ids) > 1:
                    model_input = prompt.append(tt.EncodedTextChunk(tokens=action_ids[:-1]))
                pending.append((prompt.length, model_input, action_ids, advantage, future))

    # --- Phase 2: collect futures and assemble datums ---
    datums: list[tt.Datum] = []

    for prompt_len, model_input, action_ids, advantage, future in pending:
        ref_logprobs = list(future.result())[-len(action_ids) :]
        if len(ref_logprobs) != len(action_ids) or any(lp is None for lp in ref_logprobs):
            raise RuntimeError(
                f"Tinker returned no reference logprob for some of {len(action_ids)} action tokens"
            )

        # Prompt positions stay zero (masked); the last one predicts the first action token.
        masked = prompt_len - 1
        datum = _build_datum(
            model_input,
            [0] * masked + action_ids,
            [0.0] * masked + ref_logprobs,
            [0.0] * masked + [advantage] * len(action_ids),
        )
        if datum is not None:
            datums.append(datum)

    return datums


# ---------------------------------------------------------------------------
# Training step (follows GRPO reference pattern)
# ---------------------------------------------------------------------------


def train_step(
    training_client: "TrainingClient",
    datums: list["tt.Datum"],
    config: GRPOConfig,
) -> dict[str, float]:
    """Execute one gradient update via Tinker using importance_sampling loss.

    Submits ``forward_backward`` and ``optim_step`` back-to-back before
    blocking on either.  Tinker processes operations in discrete ~10 s
    clock cycles; submitting both futures in the same cycle avoids paying
    a full cycle penalty for the optimiser step.

    Returns
    -------
    Dict with ``"loss"`` and ``"n_datums"`` for logging.
    """
    import tinker.types as tt

    if not datums:
        return {"loss": 0.0, "n_datums": 0}

    adam_params = tt.AdamParams(
        learning_rate=config.learning_rate, beta1=config.beta1, beta2=config.beta2, eps=config.eps
    )

    # Submit both futures before blocking — lands in same Tinker cycle
    fwd_bwd_future = training_client.forward_backward(datums, loss_fn="importance_sampling")
    optim_step_future = training_client.optim_step(adam_params)

    # Block and collect results
    fwd_bwd_result = fwd_bwd_future.result()
    optim_result = optim_step_future.result()

    loss = fwd_bwd_result.metrics.get("loss:sum", float("nan"))

    metrics: dict[str, float] = {"loss": loss, "n_datums": len(datums)}
    if optim_result.metrics:
        metrics.update(optim_result.metrics)

    return metrics
