"""Tests for the synthetic task generator: it must produce schema-conformant
CuaTasks that exercise the full schema+eval path without network access or
any real external dataset present."""
from __future__ import annotations

from cua_bench_s1.datagen.generator import generate_dataset, generate_task
from cua_bench_s1.datagen.specs import EXAMPLE_APPS
from cua_bench_s1.eval.adapter import OracleAdapter
from cua_bench_s1.eval.runner import run
from cua_bench_s1.eval.scoring import accuracy
from cua_bench_s1.task import CuaTask, FAMILIES


def test_generate_task_produces_valid_task(tmp_path):
    app = EXAMPLE_APPS[0]
    task = generate_task(app, seed=1, modality_available=("text",), out_dir=tmp_path)
    assert isinstance(task, CuaTask)
    assert task.family in FAMILIES
    assert task.ax_tree is not None
    assert task.screenshot is None
    assert task.options
    assert set(task.expected.keys()) == {opt.element_id for opt in task.options}


def test_generate_task_multimodal_writes_screenshot(tmp_path):
    app = EXAMPLE_APPS[0]
    task = generate_task(app, seed=2, modality_available=("multimodal",), out_dir=tmp_path)
    assert task.screenshot is not None
    assert (tmp_path / task.screenshot).exists()


def test_generate_task_is_deterministic_given_seed(tmp_path):
    app = EXAMPLE_APPS[0]
    t1 = generate_task(app, seed=42, modality_available=("text",), out_dir=tmp_path)
    t2 = generate_task(app, seed=42, modality_available=("text",), out_dir=tmp_path)
    assert t1.ax_tree == t2.ax_tree
    assert t1.expected == t2.expected


def test_generated_dataset_scores_perfectly_under_oracle(tmp_path):
    apps = EXAMPLE_APPS[:3]
    tasks = generate_dataset(apps, n_per_app=2, seed=0, modality_available=("text",), out_dir=tmp_path)
    assert len(tasks) == len(apps) * 2
    results = run(tasks, OracleAdapter(), "text")
    assert accuracy(results) == 1.0


def test_app_without_its_own_goal_falls_back_to_a_family_phrasing(tmp_path):
    from dataclasses import replace

    from cua_bench_s1.datagen.entities import GOAL_TEMPLATES

    app = replace(EXAMPLE_APPS[0], app_id="goalless_app", goal="")
    goals = {
        generate_task(app, seed=s, modality_available=("text",), out_dir=tmp_path)
        .provenance["synthetic_goal"]
        for s in range(30)
    }
    phrasings = {t.format(title=app.title) for t in GOAL_TEMPLATES[app.family]}
    assert goals
    assert goals <= phrasings
    # Sampled per task, not one fixed sentence the model could learn to strip.
    assert len(goals) > 1


def test_rejected_duplicate_keeps_the_screenshot_of_the_accepted_task(tmp_path):
    from cua_bench_s1.task import ContentDeduper

    deduper = ContentDeduper()

    def generate():
        return generate_dataset(EXAMPLE_APPS[:1], n_per_app=2, seed=0,
                                modality_available=("multimodal",), out_dir=tmp_path,
                                deduper=deduper, max_attempts=1)

    tasks = generate()
    assert len(tasks) == 2
    assert generate() == []  # the same seeds again: every task is a duplicate
    assert all((tmp_path / task.screenshot).exists() for task in tasks)
