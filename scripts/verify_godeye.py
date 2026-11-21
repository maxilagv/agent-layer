#!/usr/bin/env python3
"""Repeat local GodEye qualification and record outcomes against maintained inputs."""
import datetime
import json
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import time

from source_fingerprint import fingerprint

ROOT = pathlib.Path(__file__).resolve().parents[1]


def main():
    cargo = shutil.which('cargo') or str(pathlib.Path.home() / '.cargo/bin/cargo')
    output = ROOT / 'target/verification/godeye'
    output.mkdir(parents=True, exist_ok=True)
    checks = [
        ('format', [cargo, 'fmt', '--all', '--check']),
        ('clippy', [cargo, 'clippy', '--workspace', '--all-targets', '--locked', '--', '-D', 'warnings']),
        ('workspace_tests', [cargo, 'test', '--workspace', '--locked']),
        ('build', [cargo, 'build', '-p', 'layeragent-cli', '--locked']),
        ('system_smoke', [sys.executable, 'tests/system_smoke.py']),
        ('authentication_smoke', [sys.executable, 'tests/auth_smoke.py']),
        ('recovery_smoke', [sys.executable, 'tests/recovery_smoke.py']),
        ('cooperative_smoke', [sys.executable, 'tests/cooperative_smoke.py']),
        ('cooperative_tui_smoke', [sys.executable, 'tests/cooperative_tui_smoke.py']),
        *[(f'godeye_loopback_{i}', [sys.executable, 'tests/godeye_smoke.py']) for i in range(1, 4)],
        ('native_confinement', [sys.executable, 'scripts/run_native_tests.py', '--user-service']),
        ('native_cooperative', [sys.executable, 'tests/cooperative_smoke.py', '--native', '--user-service']),
        ('native_godeye', [sys.executable, 'tests/godeye_smoke.py', '--native', '--user-service']),
        ('release_hygiene', [sys.executable, 'tests/release_hygiene.py']),
    ]
    report = {**fingerprint(ROOT), 'utc': datetime.datetime.now(datetime.timezone.utc).isoformat(),
              'platform': platform.system().lower() + '-' + platform.machine(),
              'paid_model_calls': 0, 'external_attack_targets': 0, 'checks': []}
    for name, command in checks:
        started = time.monotonic()
        log = output / f'{name}.log'
        print('START ' + name, flush=True)
        try:
            with log.open('w') as stream:
                result = subprocess.run(command, cwd=ROOT, stdout=stream, stderr=subprocess.STDOUT,
                                        timeout=1200, env=dict(os.environ))
            code = result.returncode
            status = 'passed' if code == 0 else 'failed'
            if name.startswith('native_') and code and any(text in log.read_text() for text in (
                    'native qualification requires', 'Failed to connect to', 'No medium found',
                    'Failed to start transient service', 'Access denied')):
                status = 'blocked'
        except (OSError, subprocess.TimeoutExpired) as error:
            code, status = None, 'blocked'
            with log.open('a') as stream:
                stream.write(type(error).__name__ + ': check could not complete\n')
        entry = {'name': name, 'status': status, 'exit_code': code,
                 'seconds': round(time.monotonic() - started, 3), 'log': str(log.relative_to(ROOT))}
        totals = re.findall(r'test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored', log.read_text())
        if totals:
            entry['tests'] = {key: sum(int(row[i]) for row in totals)
                              for i, key in enumerate(('passed', 'failed', 'ignored'))}
        report['checks'].append(entry)
        print(json.dumps(entry), flush=True)
        # The CLI executable must match the tested source before any runtime check.
        if status != 'passed' and name in ('format', 'clippy', 'workspace_tests', 'build'):
            for skipped, _ in checks[len(report['checks']):]:
                report['checks'].append({'name': skipped, 'status': 'skipped',
                                         'reason': 'prerequisite check did not pass'})
            break
    report['checks'].append({'name': 'live_paid_provider_quality', 'status': 'skipped',
                             'reason': 'No paid inference or external attack target was authorized for verification.'})
    report['source_changed_during_verification'] = fingerprint(ROOT)['source_sha256'] != report['source_sha256']
    report['automated_passed'] = all(c['status'] == 'passed' for c in report['checks'][:-1]) and not report['source_changed_during_verification']
    report['universal_production_qualification'] = False
    (ROOT / 'docs/godeye-verification.json').write_text(json.dumps(report, indent=2) + '\n')
    print(json.dumps({'automated_passed': report['automated_passed'],
                      'report': 'docs/godeye-verification.json'}), flush=True)
    return 0 if report['automated_passed'] else 1


if __name__ == '__main__':
    raise SystemExit(main())
