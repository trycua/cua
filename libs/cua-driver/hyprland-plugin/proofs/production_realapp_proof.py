"""Reviewed native Calc/Inkscape plans through normal direct Driver MCP.

Run only in a prepared disposable Hyprland desktop. This runner never signs a
grant, sends TARGET/input packets, or installs policy. A trace socket is optional
for package smoke and mandatory for continuous isolation/no-dispatch proof.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import io
import json
import math
import os
from pathlib import Path
import select
import subprocess
import threading
import time
import xml.etree.ElementTree as ET
import zipfile

from harness_paths import harness_file  # Also puts tests/ helpers on sys.path.
from driver_input_live import state, wait_for, wm
from primary_trace import Trace, analyze
from primary_observer import PrimaryObserver, verify_negative_control as verify_primary_control
from production_app_smoke import (EXECUTABLES, NS, add_provenance_arguments, digest, ground, package_owner, profile_packages,
                                  provenance as runtime_provenance, OBSERVATION_ATTEMPTS, OBSERVATION_TIMEOUT_MS, identity_unproven_only,
                                  require_complete)
from production_mcp import DirectMCP, assert_distinct_runtimes, stop_process
import production_pointer_grounding as pointer_grounding
from realapp_proof import cleanup_all, rect_position, released_synthetic_input


TOOLS = {'click', 'type_text', 'press_key', 'scroll', 'drag'}
RESERVED = {'pid', 'window_id', 'session', 'delivery_mode'}
POINTER_EPISODES = ('clicks', 'scroll-away', 'scroll-back', 'drags', 'save')
PRIMARY_LIFETIME_MS = 60000
SMOKE_STEPS = {
    'calc': {'insert': ('type_text', {'text': 'abc'}),
             'commit': ('press_key', {'key': 'Return'}),
             'save': ('press_key', {'key': 's', 'modifiers': ['ctrl']})},
    'inkscape': {'select': ('press_key', {'key': 'a', 'modifiers': ['ctrl']}),
                 'move': ('press_key', {'key': 'Right'}),
                 'save': ('press_key', {'key': 's', 'modifiers': ['ctrl']})},
}


def manifest_tool_messages(tool):
    # authorization.rs -> AuthorizationError::Denied -> permission_denied_result.
    return {f"Permission denied: capability manifest denies tool '{tool}'",
            f"Permission denied: tool '{tool}' is outside the capability manifest"}


def validate_plan(plan):
    app_profile = plan.get('app_profile', 'calc-inkscape')
    profile_packages(app_profile)
    inkscape_only = app_profile == 'inkscape-only'
    if inkscape_only:
        assert all(spec['app'] == 'inkscape' for spec in plan['agents']), \
            'inkscape-only profile requires canonical Inkscape targets'
    assert plan['purpose'] in ('apps', 'policy', 'policy_cache', 'negative_control', 'capacity')
    assert type(plan.get('moving_primary', False)) is bool
    assert not (plan.get('moving_primary') and plan['purpose'] == 'negative_control'), \
        'negative control requires a parked primary'
    capacity = plan['purpose'] == 'capacity'
    policy_cache = plan['purpose'] == 'policy_cache'
    episode = plan.get('pointer_episode')
    if 'pointer_episode' in plan:
        assert plan['purpose'] == 'apps' and isinstance(episode, dict), 'invalid pointer episode'
        assert set(episode) == {'name', 'index', 'count'}, 'invalid pointer episode metadata'
        assert type(episode['count']) is int and episode['count'] == len(POINTER_EPISODES)
        assert type(episode['index']) is int and 0 <= episode['index'] < len(POINTER_EPISODES)
        assert episode['name'] == POINTER_EPISODES[episode['index']], 'pointer episode order mismatch'
        assert type(plan.get('require_overlap', False)) is bool
        assert plan.get('require_overlap', False) == (episode['name'] == 'drags'), \
            'only the drag episode requires overlap'
        assert not plan.get('moving_primary') or episode['name'] == 'drags', \
            'only the drag episode may move the primary'
    assert (len(plan['agents']) == 3 if capacity else 1 <= len(plan['agents']) <= 2)
    if policy_cache:
        assert len(plan['agents']) == 1, 'policy_cache needs one persistent runtime'
        assert not plan.get('moving_primary') and not plan.get('require_overlap'), \
            'policy_cache requires serial actions and a parked primary'
        spec = plan['agents'][0]
        assert spec['app'] in ('calc', 'inkscape'), 'policy_cache needs a reviewed Calc or Inkscape target'
        assert isinstance(spec['name'], str) and spec['name'], 'policy_cache needs a fixed session'
        profile = spec['profile']
        assert profile['mode'] in ('standard', 'bounded', 'unrestricted')
        assert profile.get('manifest') and profile.get('approve_manifest') is True, \
            'policy_cache needs an approved reviewed manifest'
        assert profile['mode'] != 'unrestricted' or profile.get('acknowledge_unrestricted') is True, \
            'unrestricted policy_cache needs explicit acknowledgement'
        assert len(plan['phases']) == 3, 'policy_cache needs allow, deny, fresh allow'
        for index, step in enumerate(plan['phases']):
            assert 'parallel' not in step and step.get('agent') == 0, 'policy_cache must reuse agent 0 serially'
            expected = step.get('expect', {'kind': 'dispatched'})
            if index == 1:
                assert expected.get('kind') == 'refused' and expected.get('reason') == 'permission_denied', \
                    'policy_cache denial must be permission_denied'
                assert expected.get('message') in manifest_tool_messages(step['tool']), \
                    'policy_cache needs an exact manifest tool-ceiling refusal'
            else:
                assert expected == {'kind': 'dispatched'}, 'policy_cache permitted calls must dispatch'
        tools = [step['tool'] for step in plan['phases']]
        assert tools[0] == tools[2] and tools[0] != tools[1], 'policy_cache needs a distinct denied tool'
    if capacity:
        assert not plan.get('moving_primary'), 'capacity requires a parked primary'
        assert not plan.get('require_overlap'), 'capacity establishes persistent lanes serially'
        assert {spec['app'] for spec in plan['agents'][:2]} == ({'inkscape'} if inkscape_only else {'calc', 'inkscape'})
        assert all(spec['app'] in ('calc', 'inkscape') for spec in plan['agents'])
        assert len(plan['phases']) == 3, 'capacity needs two admissions and one refusal'
        for index, step in enumerate(plan['phases']):
            assert 'parallel' not in step and step.get('agent') == index, 'capacity must run agents 0, 1, 2 serially'
            expected = {'kind': 'dispatched'} if index < 2 else {'kind': 'refused', 'reason': 'lane_busy'}
            assert step.get('expect', {'kind': 'dispatched'}) == expected, 'incorrect capacity expectation'
    if plan['purpose'] == 'apps':
        assert len(plan['agents']) == 2
        assert {spec['app'] for spec in plan['agents']} == ({'inkscape'} if inkscape_only else {'calc', 'inkscape'})
        if episode and episode['name'] != 'save':
            assert plan.get('outputs', []) == [], 'intermediate pointer episodes do not save outputs'
        else:
            assert len(plan['outputs']) == 2 and {oracle['agent'] for oracle in plan['outputs']} == {0, 1}
    targets = [spec['target'] for spec in plan['agents']]
    assert len({target['pid'] for target in targets}) == len(targets), 'apps must be distinct processes'
    assert plan['foreground']['pid'] not in {target['pid'] for target in targets}
    for target in targets:
        assert set(target) == {'pid', 'window_id'}
        assert type(target['pid']) is int and target['pid'] > 0
        if capacity or policy_cache or inkscape_only:
            assert type(target['window_id']) is int and target['window_id'] > 0, 'reviewed target needs an exact window id'
    if inkscape_only:
        assert len({target['window_id'] for target in targets}) == len(targets), 'apps must be distinct native clients'
        documents = [Path(spec['document']) for spec in plan['agents']]
        assert all(path.is_absolute() and path.suffix == '.svg' for path in documents), \
            'Inkscape targets require absolute synthetic SVG document paths'
        assert len({path.resolve() for path in documents}) == len(documents), 'each target needs a distinct document'
        outputs = plan.get('outputs', [])
        assert len({Path(oracle['path']).resolve() for oracle in outputs}) == len(outputs), \
            'each Inkscape lane needs its own saved SVG'
        for oracle in outputs:
            assert oracle.get('format') == 'svg' and not oracle.get('zip_member'), 'need plain saved SVG oracles'
            assert Path(oracle['path']).suffix == '.svg' and oracle.get('rect_translation'), \
                'need a saved SVG rectangle translation oracle per lane'
            assert all(type(value) in (int, float) and math.isfinite(value)
                       for bounds in oracle['rect_translation'] for value in bounds), 'invalid SVG translation bounds'
            assert any(low > 0 or high < 0 for low, high in oracle['rect_translation']), \
                'saved SVG oracle must require actual rectangle movement'
            assert Path(oracle['path']).resolve() == documents[oracle['agent']].resolve(), \
                'saved SVG oracle does not belong to its target lane'
    assert plan['phases'], 'empty plan cannot pass'
    if inkscape_only and plan['purpose'] == 'apps' and plan.get('require_overlap'):
        selected = set()
        for phase in plan['phases']:
            for step in phase.get('parallel', [phase]):
                if step.get('smoke_stage') == 'select':
                    assert 'parallel' not in phase, 'lane binding requires serial selection'
                    assert step['agent'] not in selected, 'lane binding requires one selection per agent'
                    selected.add(step['agent'])
                if step.get('pointer_stage') == 'move_rectangle':
                    assert selected == {0, 1}, 'both lane bindings must precede overlapping drags'
        assert selected == {0, 1}, 'overlap requires both serial lane selections'
    for phase in plan['phases']:
        if phase.get('negative_control'):
            assert plan['purpose'] == 'negative_control'
            continue
        assert plan['purpose'] != 'negative_control'
        steps = phase.get('parallel', [phase])
        indexes = [step['agent'] for step in steps]
        assert len(indexes) == len(set(indexes)), 'concurrent calls need separate runtimes'
        assert all(type(i) is int and 0 <= i < len(targets) for i in indexes)
        for step in steps:
            assert step['tool'] in TOOLS
            assert not RESERVED.intersection(step['arguments']), 'action overrides reviewed ownership'
            if 'smoke_stage' in step:
                app = plan['agents'][step['agent']].get('app')
                stage = step['smoke_stage']
                assert app in SMOKE_STEPS and isinstance(stage, str) and stage in SMOKE_STEPS[app], \
                    'invalid app smoke stage'
                assert (step['tool'], step['arguments']) == SMOKE_STEPS[app][stage], \
                    'smoke stage must match its exact keyboard action'
            if 'pointer_stage' in step:
                app = plan['agents'][step['agent']].get('app')
                stage = step['pointer_stage']
                assert 'smoke_stage' not in step and plan['purpose'] == 'apps'
                assert app in pointer_grounding.STAGES and stage in pointer_grounding.STAGES[app]
                assert step['tool'] == pointer_grounding.STAGES[app][stage] and step['arguments'] == {}, \
                    'pointer stages derive their exact arguments from the fresh image'
                assert step.get('expect', {'kind': 'dispatched'}) == {'kind': 'dispatched'}
            expected = step.get('expect', {'kind': 'dispatched'})
            assert expected['kind'] in ('dispatched', 'refused', 'partial', 'unknown')
            if expected['kind'] == 'refused':
                assert expected['reason']
                assert len(steps) == 1, 'no-dispatch proof needs a quiet measurement interval'
            if plan['purpose'] == 'policy':
                assert expected['kind'] == 'refused', 'policy plans measure denial, not app effects'
    for oracle in plan.get('outputs', []):
        assert 0 <= oracle['agent'] < len(targets)
        assert oracle.get('attributes') or oracle.get('rect_translation') or 'text' in oracle
        if 'rect_translation' in oracle:
            assert len(oracle['rect_translation']) == 2
            assert all(len(bounds) == 2 and bounds[0] <= bounds[1] for bounds in oracle['rect_translation'])


def check_response(result, expected):
    """Classify delivery independently from app effect; never retry any case."""
    content = result.get('structuredContent', {})
    kind = expected['kind']
    delivery = content.get('delivery')
    if kind == 'refused':
        policy_refusal = content.get('status') == 'refused' and isinstance(content.get('refusal'), dict)
        reason = content['refusal'].get('code') if policy_refusal else content.get('reason')
        assert result.get('isError') is True and reason == expected['reason'], result
        assert content.get('effect') == 'refused' or (policy_refusal and 'effect' not in content), result
        assert delivery is None, 'refusal must not imply acknowledged delivery'
    elif kind == 'partial':
        assert content.get('effect') == 'partial', result
        assert isinstance(delivery, dict) and type(delivery.get('delivered_count')) is int, result
        assert delivery['delivered_count'] >= 0
    elif kind == 'unknown':
        assert isinstance(delivery, dict) and delivery.get('mode') == 'unknown', result
        assert content.get('effect') in ('partial', 'unverifiable'), result
    else:
        assert not result.get('isError') and content.get('effect') in ('confirmed', 'unverifiable'), result
        assert delivery is None or delivery.get('mode') == 'background', result
    if kind != 'refused':
        assert content.get('route') == 'synthetic_events', 'not plugin input evidence'
    return {'expected': kind, 'observed': content, 'app_effect_verified': False}


def trace_interval(before, after):
    """Validate complete active prefixes before interpreting their difference."""
    for page in (before, after):
        assert isinstance(page, dict), 'missing dispatch telemetry'
        assert page.get('hook') is True and page.get('active') is True, 'dispatch telemetry is not live'
        assert page.get('overflow') is False and page.get('timed_out') is False, 'dispatch telemetry dropped events'
        rows = page.get('events')
        assert isinstance(rows, list) and rows, 'empty dispatch telemetry'
        assert type(page.get('count')) is int and page['count'] == len(rows), 'incomplete dispatch telemetry'
        assert isinstance(rows[-1], list) and len(rows[-1]) in (7, 9), 'malformed dispatch telemetry'
        # Reuse the canonical row/order validator with a local end sentinel;
        # the real stopped trace is still required during cleanup.
        last = rows[-1]
        assert type(last[0]) is int, 'malformed trace sequence'
        stopped = {**page, 'active': False, 'count': len(rows) + 1,
                   'events': rows + [[last[0] + 1, last[1], 'stop', *last[3:5], 0, 0]]}
        assert analyze(stopped).get('telemetry_complete') is True, 'incomplete dispatch telemetry'
        assert not any(row[2] == 'stop' for row in rows), 'trace already stopped'
    assert after['events'][:before['count']] == before['events'], 'trace history changed'
    return after['events'][before['count']:]


def assert_no_dispatch(before, after):
    """Zero completions alone is insufficient: reject every synthetic event."""
    events = trace_interval(before, after)
    assert not any(row[5] in (1, 2) or row[2] == 'agent_admitted' for row in events), \
        'denied call reached a synthetic lane'


def passive_focus_evidence(before, after, complete_trace):
    """Pair compositor state with wire presence; passive focus grants no input."""
    page = before['trace']
    trace_interval(page, page)
    assert analyze(complete_trace).get('telemetry_complete') is True
    assert complete_trace['events'][:page['count']] == page['events'], 'focus trace history changed'
    presence = {'pointer_enter', 'pointer_motion'}
    lanes = {row[5] for row in page['events'] if row[2] in presence and row[5] in (1, 2)}
    assert lanes, 'no passive pointer was observed'
    states = []
    for checkpoint in (before, after):
        status = checkpoint['status']
        assert status['state'] == 'input_v3_candidate' and status['input']['protocol'] == 3
        assert status['input']['test_only'] is False and status['input']['transport_ready'] is True
        values = status['input']['lanes']
        assert len(values) == 2 and {value['lane'] for value in values} == {0, 1}
        values = {value['lane'] + 1: value for value in values}
        for lane in lanes:
            value = values[lane]
            assert value['lease_active'] is False and value['drag_active'] is False
            assert value['held_button'] == 0 and value['held_keys'] == 0 and value['keyboard_focus'] is False
        states.append(values)
    for lane in lanes:
        assert states[0][lane]['pointer_focus'] is True and states[0][lane]['reserved'] is True
        assert states[1][lane]['pointer_focus'] is True and states[1][lane]['reserved'] is False
        assert states[0][lane]['epoch'] == states[1][lane]['epoch']
        assert states[0][lane]['desktop_generation'] == states[1][lane]['desktop_generation']
        own = [row for row in page['events'] if row[5] == lane]
        leaves = [row for row in own if row[2] == 'pointer_leave']
        if leaves:
            # A previous episode may leave an inert pointer on this lane.
            # Its one retirement must precede this episode's first admission
            # and pointer use. Never ignore leave/re-enter during an action.
            admitted = [row for row in own if row[2] == 'agent_admitted']
            used = [row for row in own if row[2] in presence]
            assert len(leaves) == 1 and own[0] == leaves[0] and admitted and \
                leaves[0][0] < admitted[0][0] < used[0][0], 'same-target action churned pointer focus'
        tail = [row for row in complete_trace['events'][page['count']:] if row[5] == lane]
        assert not tail, 'runtime close changed inert pointer presence or sent new input'
    return {'verified': True, 'scope': 'passive-focus-without-authority-and-runtime-close', 'lanes': sorted(lanes)}


def read_input_status():
    return json.loads(subprocess.run(['hyprctl', '-j', 'cua:status'], check=True,
                                    capture_output=True, text=True, timeout=5).stdout)


def capacity_lane(before, after, tool):
    """Identify one admitted, exercised, completed compositor lane, not a PID."""
    events = trace_interval(before, after)
    synthetic = [row for row in events if row[5] in (1, 2)]
    lanes = {row[5] for row in synthetic}
    assert len(lanes) == 1, 'capacity action must exercise exactly one compositor lane'
    input_kind = {'click': 'pointer_button', 'drag': 'pointer_button',
                  'scroll': 'pointer_axis', 'type_text': 'keyboard_key',
                  'press_key': 'keyboard_key'}[tool]
    completion = 'agent_drag_end' if tool == 'drag' else 'agent_action_end'
    admissions = [row[0] for row in synthetic if row[2] == 'agent_admitted']
    inputs = [row[0] for row in synthetic if row[2] == input_kind]
    completions = [row[0] for row in synthetic if row[2] == completion]
    assert admissions and inputs and completions, 'capacity needs admission, input, and completion evidence'
    assert min(admissions) < min(inputs) <= max(inputs) < max(completions), 'unordered capacity dispatch'
    return lanes.pop()


def bound_drag_lanes(actions):
    """Map agents to lanes proven by their own serial select hotkey, never by order."""
    bound = {}
    for row in actions:
        # Only bound plans record lane evidence; its absence is rejected where required.
        if row.get('tool') != 'press_key' or row.get('smoke_stage') != 'select' or 'compositor_lane' not in row:
            continue
        lane = row['compositor_lane']
        assert type(lane) is int and lane in (1, 2), 'invalid select compositor lane evidence'
        assert row['agent'] not in bound, 'agent bound to a lane twice'
        assert lane not in bound.values(), 'agents share a compositor lane'
        bound[row['agent']] = lane
    return bound


def verify_capacity(actions):
    assert len(actions) == 3 and [row['agent'] for row in actions] == [0, 1, 2], 'incomplete capacity actions'
    assert all(row['expected'] == 'dispatched' for row in actions[:2])
    for row in actions[:2]:
        check_response({'structuredContent': row['observed']}, {'kind': 'dispatched'})
    assert {row.get('compositor_lane') for row in actions[:2]} == {1, 2}, 'capacity needs distinct compositor lanes'
    refusal = actions[2]
    assert refusal['expected'] == 'refused' and refusal.get('no_dispatch') == 'verified'
    check_response({'isError': True, 'structuredContent': refusal['observed']},
                   {'kind': 'refused', 'reason': 'lane_busy'})
    return {'result': 'verified', 'lanes': [row['compositor_lane'] for row in actions[:2]],
            'refused_agent': 2, 'reason': 'lane_busy'}


def capacity_reservations(status, lanes, previous):
    assert status['state'] == 'input_v3_candidate'
    assert status['input']['protocol'] == 3 and status['input']['test_only'] is False
    assert status['input']['transport_ready'] is True
    values = status['input']['lanes']
    assert len(values) == 2 and {row['lane'] for row in values} == {0, 1}
    values = {row['lane'] + 1: row for row in values}
    retained = {}
    for lane in lanes:
        row = values[lane]
        assert row['reserved'] is True, 'capacity owner lost its lane reservation'
        assert row['lease_active'] is False and row['drag_active'] is False
        assert row['held_button'] == 0 and row['held_keys'] == 0
        retained[lane] = {key: row[key] for key in ('epoch', 'desktop_generation')}
        if lane in previous:
            assert retained[lane] == previous[lane], 'capacity lane ownership changed'
    return retained


def check_manifest_refusal(response, expected, tool):
    content = response.get('structuredContent', {})
    assert expected['kind'] == 'refused' and response.get('isError') is True
    assert expected['reason'] == 'permission_denied'
    assert expected['message'] in manifest_tool_messages(tool)
    assert 'delivery' not in content, 'refusal must not imply acknowledged delivery'
    if content == {'code': 'permission_denied'}:
        # server.rs checks tool admission before provider dispatch. Its error
        # uses a flat code and the exact message in MCP text content, unlike
        # tool.rs's later common admission refusal envelope. Preserve both.
        assert response.get('content') == [{'type': 'text', 'text': expected['message']}], \
            'wrong MCP manifest tool-ceiling refusal'
        boundary = 'mcp-tool-admission'
    else:
        check_response(response, expected)
        assert content.get('status') == 'refused' and isinstance(content.get('refusal'), dict), \
            'policy_cache needs a common authorization refusal, not a plugin error'
        assert content['refusal'].get('message') == expected['message'], 'wrong manifest tool-ceiling refusal'
        boundary = 'core-admission'
    return {'expected': 'refused', 'observed': content, 'mcp_content': response.get('content', []),
            'refusal_boundary': boundary, 'app_effect_verified': False}


def verify_policy_cache(actions):
    assert len(actions) == 3 and [row['agent'] for row in actions] == [0, 0, 0]
    assert [row['expected'] for row in actions] == ['dispatched', 'refused', 'dispatched']
    assert actions[0]['tool'] == actions[2]['tool'] != actions[1]['tool']
    assert len({row['runtime_pid'] for row in actions}) == 1, 'policy_cache runtime changed'
    assert len({row['session'] for row in actions}) == 1, 'policy_cache session changed'
    lanes = [actions[index].get('compositor_lane') for index in (0, 2)]
    assert lanes[0] in (1, 2) and lanes[0] == lanes[1], 'policy_cache compositor lane changed'
    for index in (0, 2):
        check_response({'structuredContent': actions[index]['observed']}, {'kind': 'dispatched'})
    denied = actions[1]
    assert denied.get('no_dispatch') == 'verified'
    check_manifest_refusal({'isError': True, 'structuredContent': denied['observed'],
                            'content': denied.get('mcp_content', [])},
                           denied['expect'], denied['tool'])
    return {'result': 'verified', 'runtime_pid': actions[0]['runtime_pid'],
            'session': actions[0]['session'], 'compositor_lane': lanes[0],
            'reason': denied['expect']['reason'], 'message': denied['expect']['message'],
            'scope': 'cached-connection-manifest-tool-ceiling'}


def primary_trajectory(bounds, point, desktop):
    """The independent primary-grab helper follows the historical 160px square."""
    offsets = ([(x, 0) for x in range(20, 161, 20)] + [(160, y) for y in range(20, 161, 20)]
               + [(x, 160) for x in range(140, -1, -20)] + [(0, y) for y in range(140, -1, -20)])
    positions = [[int(bounds['x'] + point[0] + dx), int(bounds['y'] + point[1] + dy)]
                 for dx, dy in offsets]
    for x, y in positions:
        assert bounds['x'] < x < bounds['x'] + bounds['width'], 'primary trajectory leaves foreground'
        assert bounds['y'] < y < bounds['y'] + bounds['height'], 'primary trajectory leaves foreground'
        assert 0 <= x < desktop['screen_width'] and 0 <= y < desktop['screen_height'], \
            'primary trajectory leaves desktop'
    return positions


def primary_acknowledgement(stream):
    """Bound partial lines too: select followed by readline can block forever."""
    deadline, data = time.monotonic() + 2, b''
    while not data.endswith(b'\n'):
        remaining = deadline - time.monotonic()
        assert remaining > 0 and select.select([stream], [], [], remaining)[0], \
            f'primary command acknowledgement missing or incomplete: {data!r}'
        chunk = os.read(stream.fileno(), 128)
        assert chunk, f'primary command acknowledgement ended early: {data!r}'
        data += chunk
        assert len(data) <= 128, 'oversized primary command acknowledgement'
    return data.decode('ascii')


def move_primary(grab, trajectory, done, ready, commands, mark):
    """Send independent primary-seat commands, retaining every issued command."""
    while not done.wait(0.1):
        x, y = trajectory[len(commands) % len(trajectory)]
        row = {'sequence': len(commands) + 1, 'x': x, 'y': y,
               'command_ns': time.monotonic_ns(), 'acknowledgement': None, 'ack_ns': None}
        commands.append(row)
        mark('primary_motion_command', **row)
        grab.stdin.write(f'MOVE {x} {y}\n')
        grab.stdin.flush()
        row['acknowledgement'] = primary_acknowledgement(grab.stdout)
        row['ack_ns'] = time.monotonic_ns()
        mark('primary_motion_acknowledgement', **row)
        assert row['acknowledgement'] == f'MOVED {x} {y}\n', 'malformed primary command acknowledgement'
        ready.set()


def expected_primary_motion(commands, trajectory):
    """Only a complete, ordered command/acknowledgement log can define motion."""
    assert isinstance(commands, list) and commands, 'missing primary command log'
    expected, previous_ack = [], 0
    for index, row in enumerate(commands):
        assert isinstance(row, dict), 'malformed primary command log'
        assert type(row.get('sequence')) is int and row['sequence'] == index + 1, \
            'incomplete or reordered primary command log'
        assert all(type(row.get(key)) is int for key in ('x', 'y', 'command_ns', 'ack_ns')), \
            'incomplete primary command acknowledgement'
        point = [row['x'], row['y']]
        assert point == trajectory[index % len(trajectory)], 'primary command differs from trajectory'
        assert previous_ack < row['command_ns'] <= row['ack_ns'], 'unordered primary command timestamps'
        assert row.get('acknowledgement') == f'MOVED {point[0]} {point[1]}\n', \
            'malformed primary command acknowledgement'
        previous_ack = row['ack_ns']
        expected.append(point)
    return expected


def assert_primary_state(before, after, moving):
    keys = ('pid', 'address', 'workspace') if moving else before.keys()
    assert all(after[key] == before[key] for key in keys), 'primary cursor/focus/workspace changed'


def document_root(content, oracle):
    if oracle.get('zip_member'):
        with zipfile.ZipFile(io.BytesIO(content)) as archive:
            content = archive.read(oracle['zip_member'])
    root = ET.fromstring(content)
    if oracle.get('format') == 'svg':
        assert root.tag == f"{{{NS['svg']}}}svg", 'saved output is not a native SVG document'
    return root


def verify_output(before, after, oracle):
    assert before != after, 'application did not save a changed file'
    node = document_root(after, oracle).find(oracle['xpath'], oracle.get('namespaces', {}))
    assert node is not None, 'saved document lacks expected node'
    if oracle.get('format') == 'svg':
        assert node.tag == f"{{{NS['svg']}}}rect" and node.get('id'), 'saved SVG oracle must identify a rectangle'
    for key, expected in oracle.get('attributes', {}).items():
        assert node.get(key) == expected, (key, node.attrib)
    if 'text' in oracle:
        assert ''.join(node.itertext()) == oracle['text']
    if 'rect_translation' in oracle:
        original = document_root(before, oracle).find(oracle['xpath'], oracle.get('namespaces', {}))
        assert original is not None
        delta = [b - a for a, b in zip(rect_position(original), rect_position(node))]
        assert all(low <= value <= high for value, (low, high) in zip(delta, oracle['rect_translation'])), delta
        assert all(node.get(key) == original.get(key) for key in ('width', 'height'))
    return {'agent': oracle['agent'], 'file': Path(oracle['path']).name, 'verified': True}


def app_process_identity(app, pid, proc_root=Path('/proc')):
    process = proc_root / str(pid)
    executable = (process / 'exe').resolve(strict=True)
    gtk_maps = []
    if app in EXECUTABLES:
        assert executable == EXECUTABLES[app], 'noncanonical running executable'
        package_owner(executable, 'libreoffice-fresh' if app == 'calc' else 'inkscape')
        maps = (process / 'maps').read_text()
        assert '/libgtk-3.so' in maps, 'running app did not load GTK3'
        if app == 'calc':
            assert '/libvclplug_gtk3lo.so' in maps, 'Calc did not load its GTK3 backend'
        gtk_maps = [line for line in maps.splitlines()
                    if '/libgtk-3.so' in line or '/libvclplug_gtk3lo.so' in line]
    return {'pid': pid, 'executable': str(executable),
            'sha256': hashlib.sha256(executable.read_bytes()).hexdigest(),
            'gtk3_maps': gtk_maps}


def inkscape_client_identity(spec, windows, proc_root=Path('/proc')):
    """Bind a prelaunched native client to its reviewed PID, address and SVG."""
    pid = spec['target']['pid']
    matches = [window for window in windows if window.get('pid') == pid]
    assert len(matches) == 1 and matches[0].get('xwayland') is False, 'need one exact native window per app'
    window = matches[0]
    assert int(window['address'], 16) == spec['target']['window_id'], 'native client target mismatch'
    document = Path(spec['document']).resolve(strict=True)
    assert document.name in window.get('title', ''), 'native client has a different document'
    assert str(document).encode() in (proc_root / str(pid) / 'cmdline').read_bytes().split(b'\0'), \
        'native client process is not bound to the reviewed document'
    assert ET.fromstring(document.read_bytes()).tag == f"{{{NS['svg']}}}svg", 'target document is not SVG'
    return {**app_process_identity('inkscape', pid, proc_root),
            'hyprland_window': window, 'document': digest(document)}


def parallel_actions(steps, action):
    """Retain every outcome and wake siblings if one fails before the barrier.

    A grounding failure on the second agent must not become the first agent's
    empty BrokenBarrierError. No action is replayed, and successful siblings
    remain evidence even when the phase fails.
    """
    barrier = threading.Barrier(len(steps))
    def guarded(step):
        try:
            return action(step, barrier)
        except BaseException:
            barrier.abort()
            raise
    results, errors = [], []
    with ThreadPoolExecutor(max_workers=len(steps)) as pool:
        futures = [pool.submit(guarded, step) for step in steps]
        for step, future in zip(steps, futures):
            try:
                results.append(future.result())
            except Exception as error:
                errors.append({'agent': step['agent'], 'tool': step['tool'],
                               'error_type': type(error).__name__, 'message': str(error)})
    return results, errors


def provenance(args, plan):
    # Reuse exact-source, canonical ALPM and active mapped-plugin checks.
    # Hashing a file alone does not prove which module the compositor loaded.
    origin = (runtime_provenance(args, app_profile=plan['app_profile'])
              if 'app_profile' in plan else runtime_provenance(args))
    assert plan['package_versions'] == origin['packages'], 'package qualification mismatch'
    files = {'primary-grab': args.primary_grab}
    for name in ('production_realapp_proof.py', 'production_mcp.py', 'driver_input_live.py',
                 'realapp_proof.py', 'primary_trace.py', 'production_pointer_grounding.py'):
        files[name] = harness_file(name)
    windows = json.loads(subprocess.check_output(
        ['hyprctl', '-j', 'clients'], text=True, timeout=10))
    identities = {}
    for index, spec in enumerate(plan['agents']):
        pid = spec['target']['pid']
        matches = [window for window in windows if window.get('pid') == pid]
        assert len(matches) == 1 and matches[0].get('xwayland') is False, 'need one exact native window per app'
        identities[str(index)] = (inkscape_client_identity(spec, windows)
                                  if plan.get('app_profile') == 'inkscape-only' else
                                  {**app_process_identity(spec.get('app'), pid),
                                   'hyprland_window': matches[0]})
    origin['files'].update({name: {'path': str(path.resolve()),
                                  'sha256': hashlib.sha256(path.read_bytes()).hexdigest()}
                            for name, path in files.items()})
    origin['app_processes'] = identities
    if getattr(args, 'primary_observer', None):
        for name in ('primary_observer.py', 'primary_observer_fixture.py'):
            origin['files'][name] = digest(harness_file(name))
    return origin


def require_primary_active(grab, deadline_ns):
    """Do not dispatch or accept a proof after its bounded primary grab ends."""
    assert grab is not None and grab.poll() is None, 'primary grab helper exited'
    assert deadline_ns is not None and time.monotonic_ns() < deadline_ns, 'primary grab deadline expired'


def run(args):
    if not __debug__:
        raise RuntimeError('assertions must be enabled')
    plan = json.loads(args.plan.read_text())
    validate_plan(plan)
    capacity = plan['purpose'] == 'capacity'
    policy_cache = plan['purpose'] == 'policy_cache'
    args.evidence.mkdir(parents=True, exist_ok=False)
    def save(name, value):
        (args.evidence / name).write_text(json.dumps(value, indent=2))
    save('plan.json', plan)
    clients, recorder, grab, trace = [], None, None, None
    primary_observer = None
    observer_started = False
    control_intervals = []
    primary_deadline_ns = None
    moving = plan.get('moving_primary', False)
    mover = None
    motion_done, motion_ready = threading.Event(), threading.Event()
    commands, motion_errors, action_intervals = [], [], []
    capacity_traces = []
    capacity_owners = {}
    bound_owners = {}
    policy_cache_traces = []
    trajectory = None
    recording = False
    focus_before = None
    baseline_outputs = {}
    report = {'result': 'failed', 'scope': 'native-production-input-proof',
              'app_profile': plan.get('app_profile', 'calc-inkscape'),
              'full_desktop_matrix': False, 'actions': [], 'outputs': [],
              'continuous_isolation': 'unproven', 'synthetic_cleanup': 'unproven',
              'independent_primary_isolation': {'result': 'unproven'},
              'primary_mode': 'moving' if moving else 'parked'}
    if capacity:
        report['capacity'] = {'result': 'unproven'}
    if policy_cache:
        report['policy_cache'] = {'result': 'unproven'}
    timeline_lock = threading.Lock()
    observer_lock = threading.Lock()
    def mark(event, **fields):
        with timeline_lock, (args.evidence / 'timeline.jsonl').open('a') as stream:
            stream.write(json.dumps({'monotonic_ns': time.monotonic_ns(), 'event': event, **fields}) + '\n')
    def client(name, profile):
        directory = args.evidence / name
        directory.mkdir()
        return DirectMCP(args.driver, directory, profile)
    def snapshot(mcp, target, session=None, full=False, pixels=False):
        # Only a complete walk whose sole defect is a not-yet-reconciled window
        # identity is re-observed (read-only, fixed bound, exact PID/window on
        # every attempt). Input is never replayed; every strict gate still applies.
        for attempt in range(1, (OBSERVATION_ATTEMPTS if full else 1) + 1):
            if capacity or policy_cache or full:
                windows = mcp.tool('list_windows', {})
                assert not windows.get('isError'), windows
                matches = [window for window in windows['structuredContent']['windows']
                           if window.get('pid') == target['pid']]
                assert len(matches) == 1 and matches[0].get('window_id') == target['window_id'], \
                    'reviewed PID/window identity is stale or ambiguous'
            result = mcp.tool('get_window_state', {**target,
                              **({'timeout_ms': OBSERVATION_TIMEOUT_MS, 'full_output': True} if full
                                 else {'max_elements': 100, 'max_depth': 6}),
                              **({'session': session} if session else {})})
            assert not result.get('isError'), result
            content = result['structuredContent']
            if not (full and attempt < OBSERVATION_ATTEMPTS and identity_unproven_only(content)):
                break
            mark('observation_retry', pid=target['pid'], window_id=target['window_id'], attempt=attempt,
                 max_attempts=OBSERVATION_ATTEMPTS, degraded_reason=content['degraded_reason'])
        if full:
            require_complete(content)
        assert content.get('screenshot_width', 0) > 0, 'missing grounding image'
        if pixels:
            images = [row for row in result.get('content', []) if row.get('type') == 'image']
            assert len(images) == 1 and images[0].get('image_file'), 'missing exact snapshot image file'
            path = mcp.directory / images[0]['image_file']
            assert path.resolve(strict=True).parent == mcp.directory.resolve(strict=True)
            # Evidence-only path; never sent back to Driver or inserted into its
            # persisted snapshot. Pixels come from this exact MCP response.
            content = {**content, 'proof_image': str(path)}
        return content
    def action(step, barrier=None):
        index = step['agent']
        spec, mcp = plan['agents'][index], clients[index]
        if policy_cache:
            assert assert_distinct_runtimes(clients) == report['driver_processes'], 'policy_cache runtime changed'
            current_trace = trace.collect()
            trace_before = policy_cache_traces[-1] if policy_cache_traces else current_trace
            assert_no_dispatch(trace_before, current_trace)
        smoke_stage = step.get('smoke_stage')
        pointer_stage = step.get('pointer_stage')
        full = smoke_stage is not None or pointer_stage is not None
        before = snapshot(mcp, spec['target'], spec['name'], full=full, pixels=pointer_stage is not None)
        assert before['window_bounds'] == spec['bounds'], 'reviewed geometry is stale'
        if plan.get('app_profile') == 'inkscape-only':
            assert Path(spec['document']).name in before.get('window_title', ''), 'snapshot document mismatch'
        if smoke_stage is not None:
            ground(before, spec['app'], smoke_stage)
        arguments = step['arguments']
        if pointer_stage is not None:
            before_request = mcp.counter
            arguments, pointer_oracle = pointer_grounding.action(
                before, pointer_grounding.read_pixels(before['proof_image']), spec['app'], pointer_stage)
            save(f'pointer-agent-{index}-{mcp.counter}.json',
                 {'snapshot_image': before['proof_image'], 'tool': step['tool'],
                  'arguments': arguments, 'oracle': pointer_oracle})
        if policy_cache:
            # Keep the full interval quiet through fresh grounding, including
            # delayed events after the preceding denied response.
            assert_no_dispatch(trace_before, trace.collect())
        expected = step.get('expect', {'kind': 'dispatched'})
        if capacity:
            assert_distinct_runtimes(clients)
            if plan.get('app_profile') == 'inkscape-only' and capacity_owners:
                status = read_input_status()
                save(f'capacity-agent-{index}-owners-before.json', status)
                capacity_reservations(status, capacity_owners, capacity_owners)
        bind_select = bool(trace) and plan['purpose'] == 'apps' and plan.get('app_profile') == 'inkscape-only' \
            and plan.get('require_overlap', False) \
            and step['tool'] == 'press_key' and smoke_stage == 'select'
        if bound_owners:
            # Quiet pre-dispatch check (parallel siblings dispatch only after the
            # barrier): a reassigned lane would invalidate the agent->lane binding.
            status = read_input_status()
            save(f'bound-agent-{index}-{mcp.counter}-owners-before.json', status)
            capacity_reservations(status, bound_owners, bound_owners)
        if not policy_cache:
            trace_before = trace.collect() if trace and (capacity or bind_select or expected['kind'] == 'refused') else None
        if capacity:
            assert_no_dispatch(capacity_traces[-1] if capacity_traces else trace_before, trace_before)
        if barrier:
            barrier.wait(timeout=20)
        require_primary_active(grab, primary_deadline_ns)
        mark('action_start', agent=index, tool=step['tool'], runtime_pid=mcp.process.pid)
        action_start = time.monotonic_ns()
        try:
            response = mcp.tool(step['tool'], {**arguments, **spec['target'],
                                'session': spec['name'], 'delivery_mode': 'background'})
        except Exception:
            # A transport failure poisons that runtime. Preserve a fresh independent
            # after-snapshot when available without retrying the mutation.
            with observer_lock:
                snapshot(recorder, spec['target'], full=full, pixels=pointer_stage is not None)
            raise
        action_intervals.append((action_start, time.monotonic_ns()))
        mark('action_response', agent=index, response=response.get('structuredContent'), error=response.get('isError', False))
        after = snapshot(mcp, spec['target'], spec['name'], full=full, pixels=pointer_stage is not None)
        if plan.get('app_profile') == 'inkscape-only':
            assert Path(spec['document']).name in after.get('window_title', ''), 'snapshot document mismatch'
        require_primary_active(grab, primary_deadline_ns)
        result = (check_manifest_refusal(response, expected, step['tool'])
                  if policy_cache and expected['kind'] == 'refused' else check_response(response, expected))
        if smoke_stage is not None:
            ground(after, spec['app'], 'after')
            result['smoke_stage'] = smoke_stage
        if pointer_stage is not None:
            try:
                result['pointer_effect'] = pointer_grounding.verify(
                    after, pointer_grounding.read_pixels(after['proof_image']), pointer_oracle)
            except (AssertionError, pointer_grounding.GroundingUnavailable) as error:
                # Preserve later read-only state to distinguish application
                # settling from a dropped release. This remains a failed cell:
                # no extra input, changed oracle, or successful retry is allowed.
                diagnostic = {'agent': index, 'tool': step['tool'], 'response': response,
                              'oracle': pointer_oracle, 'initial': after,
                              'error': str(error), 'samples': [], 'replayed': False}
                for _ in range(2):
                    sample = {'monotonic_ns': time.monotonic_ns()}
                    diagnostic['samples'].append(sample)
                    try:
                        require_primary_active(grab, primary_deadline_ns)
                        later = snapshot(mcp, spec['target'], spec['name'], full=True, pixels=True)
                        require_primary_active(grab, primary_deadline_ns)
                        sample['snapshot'] = later
                        assert later['window_bounds'] == spec['bounds'], 'target geometry changed'
                        sample['effect'] = pointer_grounding.verify(
                            later, pointer_grounding.read_pixels(later['proof_image']), pointer_oracle)
                    except Exception as diagnostic_error:
                        sample.update(error_type=type(diagnostic_error).__name__, error=str(diagnostic_error))
                        if not isinstance(diagnostic_error, (AssertionError, pointer_grounding.GroundingUnavailable)):
                            break
                save(f'pointer-effect-failure-agent-{index}.json', diagnostic)
                raise
            result.update(app_effect_verified=True, pointer_stage=pointer_stage, arguments=arguments,
                          pointer_evidence={'before_request': before_request, 'after_request': mcp.counter})
        if policy_cache:
            trace_after = trace.collect()
            save(f'policy-cache-phase-{len(policy_cache_traces)}-trace.json',
                 {'before': trace_before, 'after': trace_after})
            policy_cache_traces.append(trace_after)
            if expected['kind'] == 'dispatched':
                result['compositor_lane'] = capacity_lane(trace_before, trace_after, step['tool'])
            else:
                result = check_manifest_refusal(response, expected, step['tool'])
                assert_no_dispatch(trace_before, trace_after)
                result.update(no_dispatch='verified', expect=expected)
            result.update(runtime_pid=mcp.process.pid, session=spec['name'])
            assert assert_distinct_runtimes(clients) == report['driver_processes'], 'policy_cache runtime changed'
        if capacity and expected['kind'] == 'dispatched':
            trace_after = trace.collect()
            save(f'capacity-agent-{index}-trace.json', {'before': trace_before, 'after': trace_after})
            capacity_traces.append(trace_after)
            result['compositor_lane'] = capacity_lane(trace_before, trace_after, step['tool'])
            assert result['compositor_lane'] not in {row.get('compositor_lane') for row in report['actions']}, \
                'capacity needs distinct compositor lanes'
        if bind_select:
            # Serial select: the only exercised lane is this agent's lane.
            trace_after = trace.collect()
            save(f'bound-agent-{index}-trace.json', {'before': trace_before, 'after': trace_after})
            lane = capacity_lane(trace_before, trace_after, step['tool'])
            assert lane not in bound_owners, 'agents share a compositor lane'
            result['compositor_lane'] = lane
            status = read_input_status()
            save(f'bound-agent-{index}-owners-after.json', status)
            bound_owners.update(capacity_reservations(status, {*bound_owners, lane}, bound_owners))
            result['persistent_owners'] = dict(bound_owners)
        if expected['kind'] == 'refused' and not policy_cache:
            result['no_dispatch'] = 'unproven'
            if trace:
                trace_after = trace.collect()
                if capacity:
                    save(f'capacity-agent-{index}-trace.json', {'before': trace_before, 'after': trace_after})
                    capacity_traces.append(trace_after)
                assert_no_dispatch(trace_before, trace_after)
                result['no_dispatch'] = 'verified'
        if capacity:
            assert_distinct_runtimes(clients)
            if plan.get('app_profile') == 'inkscape-only':
                status = read_input_status()
                save(f'capacity-agent-{index}-owners-after.json', status)
                lanes = set(capacity_owners)
                if expected['kind'] == 'dispatched':
                    lanes.add(result['compositor_lane'])
                capacity_owners.update(capacity_reservations(status, lanes, capacity_owners))
                result['persistent_owners'] = dict(capacity_owners)
        assert after['window_bounds'] == before['window_bounds']
        assert_primary_state(primary_before, wm(), moving)
        current = state(args.foreground_journal)
        assert all(current[key] == baseline[key] for key in ('clicks', 'keys', 'scroll', 'held')), current
        return {'agent': index, 'tool': step['tool'], **result}
    try:
        observer_path = getattr(args, 'primary_observer', None)
        if getattr(args, 'artifact_role', None) == 'production':
            assert observer_path and not args.trace_socket, 'production package proof requires the independent primary observer'
        if observer_path:
            assert getattr(args, 'artifact_role', None) == 'production' and not args.trace_socket, \
                'independent observer is an explicit production no-trace gate'
            assert not moving and plan['purpose'] in ('apps', 'negative_control'), \
                'independent observer currently qualifies parked app/control intervals only'
        assert not moving or args.trace_socket, 'moving primary requires continuous trace'
        assert not capacity or args.trace_socket, 'capacity requires continuous trace'
        assert not policy_cache or args.trace_socket, 'policy_cache requires continuous trace'
        save('provenance.json', provenance(args, plan))
        for index, oracle in enumerate(plan.get('outputs', [])):
            baseline_outputs[index] = Path(oracle['path']).read_bytes()
        for index, spec in enumerate(plan['agents']):
            mcp = client(f'agent-{index}', spec['profile'])
            clients.append(mcp)
            started = mcp.tool('start_session', {'session': spec['name']})
            assert not started.get('isError'), started
            assert snapshot(mcp, spec['target'], spec['name'])['window_bounds'] == spec['bounds']
        report['driver_processes'] = assert_distinct_runtimes(clients)
        recorder = client('observer', {'mode': 'unrestricted', 'acknowledge_unrestricted': True})
        fg = snapshot(recorder, plan['foreground'])['window_bounds']
        desktop = recorder.tool('get_desktop_state', {})['structuredContent']
        point = plan.get('primary_point', [300, 300])
        assert 0 < point[0] < fg['width'] and 0 < point[1] < fg['height']
        if moving:
            trajectory = primary_trajectory(fg, point, desktop)
        grab_args = [str(args.primary_grab), str(fg['x'] + point[0]), str(fg['y'] + point[1]),
                     str(desktop['screen_width']), str(desktop['screen_height'])]
        snapshot(recorder, plan['foreground'])
        primary_deadline_ns = time.monotonic_ns() + PRIMARY_LIFETIME_MS * 1_000_000
        grab = subprocess.Popen(grab_args + [str(PRIMARY_LIFETIME_MS)] + (['controlled'] if moving else []),
                                stdin=subprocess.PIPE if moving else None,
                                stdout=subprocess.PIPE, text=True)
        assert primary_acknowledgement(grab.stdout) == 'HELD\n'
        wait_for(lambda: state(args.foreground_journal)['held'])
        snapshot(recorder, plan['foreground'])
        primary_before, baseline = wm(), state(args.foreground_journal)
        assert primary_before['pid'] == plan['foreground']['pid']
        if args.trace_socket:
            assert args.trace_socket.name in ('cua-input-v3.sock', 'cua-input-v3-2.sock')
            trace = Trace(args.trace_socket)
            assert trace.hello['protocol'] == 3
            trace.exchange('TRACE_START')
        if observer_path:
            primary_observer = PrimaryObserver(observer_path, plan['foreground'], args.foreground_journal, args.evidence)
            primary_observer.start(primary_before)
            observer_started = True
        if args.record_video:
            video = recorder.tool('start_recording', {'output_dir': str(args.evidence / 'video'), 'record_video': True})
            assert not video.get('isError') and video['structuredContent']['video_active'], video
            recording = True
        if moving:
            def movement():
                try:
                    move_primary(grab, trajectory, motion_done, motion_ready, commands, mark)
                except Exception as error:
                    motion_errors.append(str(error))
                    motion_ready.set()
            mover = threading.Thread(target=movement, daemon=True)
            mover.start()
            assert motion_ready.wait(3), 'primary motion did not start'
            assert not motion_errors, motion_errors
        for phase in plan['phases']:
            require_primary_active(grab, primary_deadline_ns)
            if phase.get('negative_control'):
                assert trace or observer_started, 'warp-and-return detector requires continuous evidence'
                if observer_started:
                    assert point[0] + 40 < fg['width'] and point[1] + 30 < fg['height'], \
                        'independent canary must remain inside the primary fixture'
                snapshot(recorder, plan['foreground'])
                control_start = time.monotonic_ns()
                subprocess.run(grab_args + ['100', 'canary'], check=True, timeout=10)
                control_intervals.append((control_start, time.monotonic_ns()))
                snapshot(recorder, plan['foreground'])
                assert wm() == primary_before, 'control failed to return to identical endpoints'
            elif 'parallel' in phase:
                results, errors = parallel_actions(phase['parallel'], action)
                report['actions'].extend(results)
                if errors:
                    report['phase_errors'] = errors
                    cause = next((row for row in errors if row['error_type'] != 'BrokenBarrierError'), errors[0])
                    raise RuntimeError(f'agent {cause["agent"]} {cause["tool"]}: '
                                       f'{cause["error_type"]}: {cause["message"]}')
            else:
                report['actions'].append(action(phase))
        if capacity:
            report['capacity'] = verify_capacity(report['actions'])
        if policy_cache:
            report['policy_cache'] = verify_policy_cache(report['actions'])
        for index, oracle in enumerate(plan.get('outputs', [])):
            report['outputs'].append(verify_output(baseline_outputs[index], Path(oracle['path']).read_bytes(), oracle))
        if trace and any(row.get('pointer_stage') for row in report['actions']):
            focus_before = {'status': read_input_status(), 'trace': trace.collect()}
            save('passive-focus-before.json', focus_before)
        require_primary_active(grab, primary_deadline_ns)
        report['result'] = 'passed'
    except Exception as error:
        report['error'] = str(error)
    finally:
        # Preserve app files even after partial/unknown responses or failed assertions.
        operations = []
        if moving:
            def stop_motion():
                motion_done.set()
                try:
                    if mover:
                        mover.join(timeout=3)
                        assert not mover.is_alive(), 'primary motion worker did not stop'
                finally:
                    save('primary-motion-commands.json', commands)
                assert not motion_errors, motion_errors
            operations.append(('stop_primary_motion', stop_motion))
        def preserve(index, oracle):
            directory = args.evidence / 'saved-outputs'
            directory.mkdir(exist_ok=True)
            suffix = Path(oracle['path']).suffix
            if index in baseline_outputs:
                (directory / f'{index}-before{suffix}').write_bytes(baseline_outputs[index])
            (directory / f'{index}-after{suffix}').write_bytes(Path(oracle['path']).read_bytes())
        operations.extend((f'preserve_output_{i}', lambda i=i, o=o: preserve(i, o))
                          for i, o in enumerate(plan.get('outputs', [])))
        if recording:
            def stop_video():
                result = recorder.tool('stop_recording', {})
                assert not result.get('isError') and not result['structuredContent'].get('last_error'), result
            operations.append(('stop_video', stop_video))
        operations.extend((f'close_agent_{i}', mcp.close) for i, mcp in enumerate(clients))
        if primary_observer:
            def finish_primary_observer():
                assert observer_started, 'independent observer baseline failed'
                require_primary_active(grab, primary_deadline_ns)
                result = primary_observer.finish(action_intervals + control_intervals, wm())
                require_primary_active(grab, primary_deadline_ns)
                report['independent_primary_isolation'] = result
                if plan['purpose'] == 'negative_control':
                    report['independent_primary_control'] = verify_primary_control(result)
                    report['negative_control_detected'] = True
                else:
                    assert result['result'] == 'passed', result
            operations += [('finish_primary_observer', finish_primary_observer),
                           ('close_primary_observer', primary_observer.close)]
        if trace:
            def finish_trace():
                focus_after = None
                focus_wait_error = None
                if focus_before is not None:
                    samples = []
                    def released_focus():
                        status = read_input_status()
                        samples.append({'monotonic_ns': time.monotonic_ns(), 'status': status})
                        return all(not row['keyboard_focus'] and not row['reserved']
                                   and not row['lease_active'] and not row['drag_active']
                                   and row['held_button'] == 0 and row['held_keys'] == 0
                                   for row in status['input']['lanes'])
                    try:
                        wait_for(released_focus)
                    except Exception as error:
                        focus_wait_error = error
                    finally:
                        focus_after = {'status': samples[-1]['status'] if samples else {}, 'samples': samples}
                        save('passive-focus-after.json', focus_after)
                trace.exchange('TRACE_STOP')
                data = trace.collect()
                save('trace.json', data)
                if focus_wait_error is not None:
                    raise focus_wait_error
                require_primary_active(grab, primary_deadline_ns)
                if capacity_traces:
                    last = capacity_traces[-1]
                    assert data['events'][:last['count']] == last['events'], 'capacity trace history changed at cleanup'
                if policy_cache_traces:
                    last = policy_cache_traces[-1]
                    assert data['events'][:last['count']] == last['events'], 'policy_cache trace history changed at cleanup'
                expected_motion = None
                if moving:
                    assert not mover or not mover.is_alive(), 'primary motion worker did not stop'
                    logged = json.loads((args.evidence / 'primary-motion-commands.json').read_text())
                    expected_motion = expected_primary_motion(logged, trajectory)
                    save('expected-primary-motion.json', expected_motion)
                    overlaps = sum(any(start <= row['command_ns'] <= row['ack_ns'] <= end
                                       for start, end in action_intervals) for row in logged)
                    report['primary_commands_during_actions'] = overlaps
                    assert overlaps > 0, 'no primary movement during a Driver action'
                isolation = analyze(data, expected_motion=expected_motion)
                save('isolation.json', isolation)
                report['continuous_isolation'] = isolation['result']
                if plan['purpose'] == 'negative_control':
                    assert isolation['result'] == 'failed' and isolation['uncommanded_motion_events'] > 0
                    assert data['events'][0][3:5] == data['events'][-1][3:5]
                    report['negative_control_detected'] = True
                else:
                    assert isolation['result'] == 'passed', isolation
                if plan.get('require_overlap'):
                    assert isolation['agent_drag_overlap_ms'] >= 100, 'no proven two-lane overlap'
                assert released_synthetic_input(data)
                report['synthetic_cleanup'] = 'verified'
                if focus_before is not None:
                    report['passive_focus'] = passive_focus_evidence(focus_before, focus_after, data)
                lanes = bound_drag_lanes(report['actions'])
                for action_result in report['actions']:
                    if action_result.get('pointer_stage') in ('select_range', 'move_rectangle'):
                        if plan.get('require_overlap') and plan.get('app_profile') == 'inkscape-only':
                            assert action_result['agent'] in lanes, 'overlapping drag lacks an independent lane binding'
                        action_result['pointer_delivery'] = pointer_grounding.verify_drag_trace(
                            data, action_result['arguments'], action_result['pointer_effect'],
                            expected_lane=lanes.get(action_result['agent']))
            operations += [('finish_trace', finish_trace), ('close_trace', trace.close)]
        def release_primary():
            if grab:
                if grab.poll() is None:
                    grab.terminate()
                stop_process(grab)
                wait_for(lambda: not state(args.foreground_journal)['held'])
        operations.append(('release_primary', release_primary))
        if mover:
            def join_motion():
                # Reaping the helper also unblocks a pending acknowledgement.
                # Retain late failure evidence even when the first join failed.
                try:
                    mover.join(timeout=3)
                    assert not mover.is_alive(), 'primary motion worker did not stop after release'
                finally:
                    save('primary-motion-commands.json', commands)
            operations.append(('join_primary_motion', join_motion))
        if recorder:
            operations.append(('close_observer', recorder.close))
        errors = cleanup_all(operations)
        save('cleanup.json', {'errors': errors})
        if errors:
            report['result'] = 'failed'
        elif report['result'] == 'passed' and not trace:
            report['scope'] = 'production-package-smoke'
            if observer_started and plan['purpose'] == 'negative_control':
                report['scope'] = 'production-package-primary-control'
            elif plan['purpose'] != 'apps' or plan.get('require_overlap'):
                report['result'] = 'inconclusive'
        save('result.json', report)
    print(json.dumps(report), flush=True)
    return 0 if report['result'] == 'passed' else 1


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('driver', 'plugin', 'source', 'primary-grab', 'plan', 'evidence', 'foreground-journal'):
        parser.add_argument('--' + name, required=True, type=Path)
    add_provenance_arguments(parser)
    parser.add_argument('--trace-socket', type=Path)
    parser.add_argument('--primary-observer', type=Path)
    parser.add_argument('--record-video', action='store_true')
    raise SystemExit(run(parser.parse_args()))
