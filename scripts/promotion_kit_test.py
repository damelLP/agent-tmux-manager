#!/usr/bin/env python3
"""Sealed promotion contracts; Cargo supplies binaries for real setup tests."""
import contextlib
import errno
import fcntl
import io
import json
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from types import SimpleNamespace
from unittest.mock import patch

sys.dont_write_bytecode = True
SCRIPTS = Path(__file__).resolve().parent


class Sealed(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='prom-')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.home = self.root / 'home'
        self.home.mkdir()
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith('GIT_') and k not in ('TMUX', 'TMUX_PANE')}
        self.env.update(HOME=str(self.home), SHELL='/bin/sh',
                        PATH='/usr/local/bin:/usr/bin:/bin',
                        XDG_CONFIG_HOME=str(self.home / '.config'),
                        XDG_DATA_HOME=str(self.home / '.local/share'),
                        XDG_STATE_HOME=str(self.root / 'xdg'),
                        ATM_STATE_DIR=str(self.root / 'state'),
                        ATM_SOCKET=str(self.root / 'atm.sock'),
                        ATM_TMUX_SOCKET='promotion-test',
                        TMUX_TMPDIR=str(self.root / 'tmux'), TMPDIR=str(self.root),
                        PYTHONDONTWRITEBYTECODE='1')

    def command(self, argv, cwd=None, env=None):
        return subprocess.run(list(map(str, argv)), cwd=cwd, env=env or self.env,
                              capture_output=True, text=True, timeout=30)

    def git(self, repo, *args):
        result = self.command(['git', '-C', repo, '-c', 'user.name=Promotion fixture',
                               '-c', 'user.email=promotion@example.invalid', *args],
                              env={k: v for k, v in self.env.items() if not k.startswith('GIT_')})
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def init_repo(self, name):
        repo = self.root / name
        repo.mkdir()
        self.git(repo, '--git-dir', repo / '.git', '--work-tree', repo, 'init', '-q')
        self.assertEqual(Path(self.git(repo, 'rev-parse', '--absolute-git-dir')), repo / '.git')
        return repo

    def commit(self, repo):
        self.git(repo, 'add', '-A')
        self.git(repo, 'commit', '-qm', 'test: fixture revision')
        return self.git(repo, 'rev-parse', 'HEAD')


class ProtectedFiles(Sealed):
    def setUp(self):
        super().setUp()
        self.repo = self.init_repo('repo')
        (self.repo / 'scripts').mkdir()
        self.rules = self.repo / 'scripts/protected-files.txt'
        self.rules.write_text('judge/*\nscripts/*\n')
        (self.repo / 'judge').mkdir()
        (self.repo / 'judge/old').write_text('old')
        (self.repo / 'ordinary').write_text('unchanged')
        self.before = self.commit(self.repo)
        self.git(self.repo, 'update-ref', 'refs/remotes/origin/main', self.before)

    def report(self, *refs, env=None, ok=True, cwd=None, script=None):
        result = self.command([sys.executable, script or SCRIPTS / 'atm-protected-files.py', *refs],
                              cwd=cwd or self.repo, env=env)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        changes = {}
        for line in result.stdout.splitlines():
            if '\t' in line:
                status, path = line.split('\t', 1)
                changes[json.loads(path)] = status
        return changes, result

    # Missing deletion/status handling must not hide protected changes.
    def test_defaults_report_all_change_kinds_and_escaped_names(self):
        (self.repo / 'judge/old').unlink()
        odd = 'judge/space\tand\nnewline'
        (self.repo / odd).write_text('new')
        (self.repo / 'ordinary').write_text('not protected')
        self.rules.write_text(self.rules.read_text() + '# a comment\n')
        after = self.commit(self.repo)
        changes, result = self.report()
        self.assertEqual(changes, {'judge/old': 'D', odd: 'A', 'scripts/protected-files.txt': 'M'})
        self.assertIn(self.before, result.stdout)
        self.assertIn(after, result.stdout)

    def test_clean_and_unprotected_changes_exit_successfully(self):
        self.assertEqual(self.report(self.before, self.before)[0], {})
        (self.repo / 'ordinary').write_text('new')
        self.commit(self.repo)
        changes, result = self.report()
        self.assertEqual(changes, {})
        self.assertIn('0 protected', result.stdout)

    def test_renames_out_and_into_protected_paths_are_delete_and_add(self):
        (self.repo / 'judge/old').rename(self.repo / 'moved-out')
        (self.repo / 'ordinary').rename(self.repo / 'judge/moved-in')
        self.commit(self.repo)
        self.assertEqual(self.report()[0], {'judge/old': 'D', 'judge/moved-in': 'A'})

    def test_content_and_mode_changes_are_reported(self):
        (self.repo / 'judge/mode').write_text('mode')
        self.before = self.commit(self.repo)
        (self.repo / 'judge/mode').chmod(0o755)
        (self.repo / 'judge/old').write_text('different')
        after = self.commit(self.repo)
        self.assertEqual(self.report(self.before, after)[0], {'judge/old': 'M', 'judge/mode': 'M'})

    def test_historical_rules_survive_narrowing_and_deletion(self):
        for replacement in ('scripts/*\n', None):
            with self.subTest(replacement=replacement):
                self.git(self.repo, 'reset', '--hard', self.before)
                if replacement is None:
                    self.rules.unlink()
                else:
                    self.rules.write_text(replacement)
                (self.repo / 'judge/old').write_text('changed')
                self.commit(self.repo)
                changes, _ = self.report()
                self.assertEqual(changes['judge/old'], 'M')
                self.assertIn('scripts/protected-files.txt', changes)

    def test_historical_rules_apply_from_subdirectory(self):
        self.rules.write_text('scripts/*\n')
        (self.repo / 'judge/old').write_text('changed')
        self.commit(self.repo)
        changes, _ = self.report(cwd=self.repo / 'scripts')
        self.assertEqual(changes, {'judge/old': 'M', 'scripts/protected-files.txt': 'M'})

    def test_initial_list_introduction_and_future_fixture(self):
        self.rules.unlink()
        before = self.commit(self.repo)
        self.rules.write_text('judge/*\n')
        fixture = self.repo / 'crates/future/tests/fixtures/golden.jsonl'
        fixture.parent.mkdir(parents=True)
        fixture.write_text('{}\n')
        after = self.commit(self.repo)
        changes, _ = self.report(before, after)
        self.assertEqual(changes, {'scripts/protected-files.txt': 'A',
                                  'crates/future/tests/fixtures/golden.jsonl': 'A'})

    def test_hooks_and_clippy_config_changes_are_protected(self):
        paths = ('.githooks/pre-commit', '.githooks/pre-push',
                 '.githooks/commit-msg', 'clippy.toml')
        (self.repo / '.githooks').mkdir()
        for path in paths:
            (self.repo / path).write_text('before')
        before = self.commit(self.repo)
        for path in paths:
            (self.repo / path).write_text('after')
        after = self.commit(self.repo)
        self.assertEqual(self.report(before, after)[0], {path: 'M' for path in paths})

    # Removing any intent/rule/rubric or its admission/append judge must remain visible.
    def test_intent_rules_measures_and_their_judges_are_protected(self):
        paths = ('.atm/intent.md', '.atm/rules.md', '.atm/measures/nested/structure.md',
                 'crates/atm-org/src/intent.rs', 'crates/atm-org/tests/intent.rs',
                 'crates/atmd/src/org/intent.rs', 'crates/atmd/src/org/standing_rules.rs',
                 'crates/atmd/src/org/tasks.rs', 'crates/atmd/src/org/task_methods.rs',
                 'crates/atmd/src/org/decisions.rs', 'crates/atmd/tests/intent.rs',
                 'crates/atmd/tests/standing_rules.rs',
                 'crates/atmd/tests/fixtures/intent/methods.json',
                 'crates/atmd/tests/fixtures/standing_rules/methods.json',
                 'crates/atmd/tests/decision_conformance.rs', 'tests/atm_decide.rs')
        before = self.before
        for status, content in (('A', 'initial'), ('M', 'changed'), ('D', None)):
            with self.subTest(status=status):
                for path in paths:
                    file = self.repo / path
                    if content is None:
                        file.unlink()
                    else:
                        file.parent.mkdir(parents=True, exist_ok=True)
                        file.write_text(content)
                (self.repo / 'ordinary').write_text(status)
                after = self.commit(self.repo)
                self.assertEqual(self.report(before, after)[0], {path: status for path in paths})
            before = after

    # Policy fixture judges stay explicit even if the generic fixture glob is narrowed.
    def test_policy_fixtures_do_not_depend_on_the_generic_fixture_glob(self):
        script = self.root / 'policy-report/atm-protected-files.py'
        script.parent.mkdir()
        script.write_bytes((SCRIPTS / script.name).read_bytes())
        manifest = (SCRIPTS / 'protected-files.txt').read_text()
        script.with_name('protected-files.txt').write_text('\n'.join(
            line for line in manifest.splitlines() if line != 'crates/*/tests/fixtures/*'))
        paths = ('crates/atmd/tests/fixtures/intent/methods.json',
                 'crates/atmd/tests/fixtures/standing_rules/methods.json')
        for path in paths:
            file = self.repo / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text('before')
        before = self.commit(self.repo)
        for path in paths:
            (self.repo / path).write_text('after')
        after = self.commit(self.repo)
        self.assertEqual(self.report(before, after, script=script)[0],
                         {path: 'M' for path in paths})

    # Current shipped rules must not mask a regression in the historical-list union.
    def test_historical_intent_measures_survive_current_list_narrowing_and_deletion(self):
        files = ('.atm/intent.md', '.atm/rules.md', '.atm/measures/nested/structure.md')
        self.rules.write_text((SCRIPTS / 'protected-files.txt').read_text())
        for path in files:
            file = self.repo / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text('before')
        before = self.commit(self.repo)
        script = self.root / 'narrowed/atm-protected-files.py'
        script.parent.mkdir()
        script.write_bytes((SCRIPTS / script.name).read_bytes())
        script.with_name('protected-files.txt').write_text('scripts/*\n')
        (self.repo / '.atm/intent.md').write_text('after')
        (self.repo / '.atm/rules.md').unlink()
        (self.repo / '.atm/measures/nested/structure.md').write_text('after')
        for replacement, status in (('scripts/*\n', 'M'), (None, 'D')):
            with self.subTest(replacement=replacement):
                if replacement is None:
                    self.rules.unlink()
                else:
                    self.rules.write_text(replacement)
                after = self.commit(self.repo)
                changes, _ = self.report(before, after, script=script)
                self.assertEqual(changes, {'.atm/intent.md': 'M', '.atm/rules.md': 'D',
                                          '.atm/measures/nested/structure.md': 'M',
                                          'scripts/protected-files.txt': status})

    def test_invalid_ref_and_invalid_manifest_fail(self):
        self.report('no-such-commit', ok=False)
        self.rules.write_text('../outside\n')
        self.commit(self.repo)
        self.report(ok=False)

    def test_diverged_revisions_compare_endpoints_not_merge_base(self):
        (self.repo / 'judge/old').write_text('left')
        left = self.commit(self.repo)
        self.git(self.repo, 'checkout', '--detach', self.before)
        (self.repo / 'ordinary').write_text('right')
        right = self.commit(self.repo)
        self.assertEqual(self.report(left, right)[0], {'judge/old': 'M'})

    def test_inherited_git_selectors_cannot_redirect_report_or_fixture(self):
        decoy = self.init_repo('decoy')
        (decoy / 'sentinel').write_text('keep')
        self.commit(decoy)
        before = {str(p.relative_to(decoy)): p.read_bytes()
                  for p in (decoy / '.git').rglob('*') if p.is_file()}
        poisoned = dict(self.env, GIT_DIR=str(decoy / '.git'),
                        GIT_INDEX_FILE=str(decoy / '.git/index'), GIT_WORK_TREE=str(decoy))
        self.env = poisoned
        fresh = self.init_repo('fresh')
        (fresh / 'file').write_text('new')
        self.commit(fresh)
        self.assertEqual(self.report(env=poisoned)[0], {})
        after = {str(p.relative_to(decoy)): p.read_bytes()
                 for p in (decoy / '.git').rglob('*') if p.is_file()}
        self.assertEqual(after, before)


class Promotion(Sealed):
    def setUp(self):
        super().setUp()
        self.bin = self.root / 'bin'
        self.source = self.root / 'source'
        self.bin.mkdir()
        self.source.mkdir()
        self.log = self.root / 'setup.jsonl'
        self.modes = self.root / 'modes.json'
        self.modes.write_text('{}')
        self.env.update(PROMOTION_LOG=str(self.log), PROMOTION_MODES=str(self.modes))
        self.old = self.make_pair(self.bin, 'old')
        self.new = self.make_pair(self.source, 'new')
        (self.bin / 'unrelated').write_text('keep')

    def make_pair(self, directory, label):
        atm = '''#!/usr/bin/python3
import json, os, sys
from pathlib import Path
label = LABEL
assert sys.argv[1:] == ['setup'], sys.argv
with Path(os.environ['PROMOTION_LOG']).open('a') as log:
    log.write(json.dumps(dict(label=label, sibling=Path(__file__).with_name('atmd').read_text(),
                              home=os.environ['HOME'], socket=os.environ['ATM_SOCKET'],
                              tmux=os.environ.get('TMUX'), pane=os.environ.get('TMUX_PANE'))) + '\\n')
mode = json.loads(Path(os.environ['PROMOTION_MODES']).read_text()).get(label)
if mode == 'warning': print('Installing atm skills... failed: blocked')
if mode == 'invalid':
    sys.stdout.buffer.write(bytes([255]))
    sys.exit(7)
if mode == 'failure':
    print('setup refused', file=sys.stderr)
    sys.exit(7)
'''.replace('LABEL', repr(label))
        (directory / 'atm').write_text(atm)
        (directory / 'atmd').write_text('#!/bin/sh\n# ' + label + '\nexit 0\n')
        (directory / 'atm').chmod(0o751)
        (directory / 'atmd').chmod(0o755)
        return self.pair_bytes(directory)

    def pair_bytes(self, directory):
        return {name: ((directory / name).read_bytes(), (directory / name).stat().st_mode & 0o777)
                for name in ('atm', 'atmd')}

    def args(self, operation):
        args = ['--bin-dir', str(self.bin), '--socket', self.env['ATM_SOCKET']]
        if operation == 'install':
            args += ['--from-bin', str(self.source)]
        return args

    def call(self, operation='install', ok=True, env=None, args=None):
        script = 'atm-promote' if operation == 'install' else 'atm-rollback'
        result = self.command([sys.executable, SCRIPTS / script,
                               *(self.args(operation) if args is None else args)], env=env)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result

    def records(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()] if self.log.exists() else []

    def previous(self):
        metadata = self.bin / '.atm-promotion'
        name = json.loads((metadata / 'previous.json').read_text())['pair']
        return metadata / 'pairs' / name

    def in_process(self, operation='install'):
        import atm_promotion
        with patch.dict(os.environ, self.env, clear=True), patch.object(sys, 'argv', ['tool', *self.args(operation)]):
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                return atm_promotion.main(operation)

    # Missing either rename or setup's destination/socket override breaks this.
    def test_promote_and_idempotent_rollback_keep_regular_pairs_and_setup_routing(self):
        inherited = dict(self.env, ATM_SOCKET=str(self.root / 'inherited.sock'),
                         TMUX='foreign', TMUX_PANE='%99')
        self.call(env=inherited)
        self.assertEqual(self.pair_bytes(self.bin), self.new)
        self.assertEqual(self.pair_bytes(self.previous()), self.old)
        self.assertFalse((self.bin / 'atm').is_symlink())
        self.assertFalse((self.bin / 'atmd').is_symlink())
        self.call('rollback', env=inherited)
        archives = list((self.bin / '.atm-promotion/pairs').iterdir())
        self.assertIn(self.new, [self.pair_bytes(path) for path in archives])
        self.call('rollback', env=inherited)
        self.assertEqual(list((self.bin / '.atm-promotion/pairs').iterdir()), archives)
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        records = self.records()
        self.assertEqual([r['label'] for r in records], ['new', 'old', 'old'])
        for record, pair in zip(records, (self.new, self.old, self.old)):
            self.assertEqual(record['sibling'], pair['atmd'][0].decode())
            self.assertEqual(record['home'], str(self.home))
            self.assertEqual(record['socket'], self.env['ATM_SOCKET'])
            self.assertIsNone(record['tmux'])
            self.assertIsNone(record['pane'])
        self.assertEqual((self.bin / 'unrelated').read_text(), 'keep')

    def test_repeated_promotion_refuses_without_repointing_previous(self):
        self.call()
        marker = self.bin / '.atm-promotion/previous.json'
        previous = marker.read_bytes()
        archives = list(marker.parent.joinpath('pairs').iterdir())
        result = self.call(ok=False)
        self.assertIn('already installed', result.stderr)
        self.assertEqual(marker.read_bytes(), previous)
        self.assertEqual(list(marker.parent.joinpath('pairs').iterdir()), archives)
        self.assertEqual([r['label'] for r in self.records()], ['new'])
        self.call('rollback')
        self.assertEqual(self.pair_bytes(self.bin), self.old)

    def test_mode_only_difference_is_promoted(self):
        self.call()
        (self.source / 'atm').chmod(0o755)
        self.call()
        self.assertEqual(self.pair_bytes(self.bin), self.pair_bytes(self.source))
        self.assertEqual(self.pair_bytes(self.previous()), self.new)
        self.call('rollback')
        self.assertEqual(self.pair_bytes(self.bin), self.new)

    def test_failed_second_promotion_preserves_rollback_target(self):
        self.call()
        marker = self.bin / '.atm-promotion/previous.json'
        previous = marker.read_bytes()
        self.make_pair(self.source, 'third')
        self.modes.write_text('{"third":"failure"}')
        self.call(ok=False)
        self.assertEqual(self.pair_bytes(self.bin), self.new)
        self.assertEqual(marker.read_bytes(), previous)
        self.assertEqual([r['label'] for r in self.records()], ['new', 'third', 'new'])
        self.call('rollback')
        self.assertEqual(self.pair_bytes(self.bin), self.old)

    def test_failed_second_recovery_retains_new_backup_for_rollback(self):
        self.call()
        self.make_pair(self.source, 'third')
        self.modes.write_text('{"third":"failure","new":"failure"}')
        result = self.call(ok=False)
        self.assertIn('recovery failed', result.stderr)
        self.assertEqual(self.pair_bytes(self.previous()), self.new)
        self.modes.write_text('{}')
        self.call('rollback')
        self.assertEqual(self.pair_bytes(self.bin), self.new)

    def test_second_promotion_remembers_immediate_previous_pair(self):
        self.call()
        third = self.make_pair(self.source, 'third')
        self.call()
        self.assertEqual(self.pair_bytes(self.bin), third)
        self.assertEqual(self.pair_bytes(self.previous()), self.new)
        self.call('rollback')
        self.assertEqual(self.pair_bytes(self.bin), self.new)

    def test_setup_errors_and_zero_exit_skill_failure_restore_old_pair(self):
        for mode in ('failure', 'warning'):
            with self.subTest(mode=mode):
                self.modes.write_text(json.dumps({'new': mode}))
                result = self.call(ok=False)
                self.assertIn('restored', result.stderr)
                self.assertEqual(self.pair_bytes(self.bin), self.old)
                self.assertEqual(self.pair_bytes(self.previous()), self.old)
                self.assertEqual([r['label'] for r in self.records()][-2:], ['new', 'old'])

    def test_recovery_setup_failure_keeps_old_pair_and_reports_both_outcomes(self):
        self.modes.write_text('{"new":"failure","old":"failure"}')
        result = self.call(ok=False)
        self.assertIn('recovery failed', result.stderr)
        self.assertIn('setup', result.stderr)
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.assertEqual([r['label'] for r in self.records()], ['new', 'old'])

    def test_rollback_setup_failure_keeps_requested_old_pair(self):
        self.call()
        self.modes.write_text('{"old":"failure"}')
        self.call('rollback', ok=False)
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.modes.write_text('{}')
        self.call('rollback')

    def test_invalid_setup_output_still_restores_pair(self):
        self.modes.write_text('{"new":"invalid"}')
        self.call(ok=False)
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.assertEqual([r['label'] for r in self.records()], ['new', 'old'])

    def test_timeout_prints_partial_setup_output(self):
        import atm_promotion
        output, errors = io.StringIO(), io.StringIO()
        with patch.object(atm_promotion.subprocess, 'run', side_effect=subprocess.TimeoutExpired(
                ['atm', 'setup'], 60, output=b'partial output\\n', stderr=b'partial error\\n')):
            with patch.dict(os.environ, self.env, clear=True), contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
                with self.assertRaises(subprocess.TimeoutExpired):
                    atm_promotion.setup(self.bin, Path(self.env['ATM_SOCKET']))
        self.assertIn('partial output', output.getvalue())
        self.assertIn('partial error', errors.getvalue())

    def test_unexpected_exception_or_interrupt_restores_pair_and_runs_old_setup(self):
        import atm_promotion
        for error in (UnicodeEncodeError('ascii', 'é', 0, 1, 'injected'), KeyboardInterrupt()):
            with self.subTest(error=type(error).__name__):
                for name, (data, mode) in self.old.items():
                    (self.bin / name).write_bytes(data)
                    (self.bin / name).chmod(mode)
                real_replace = os.replace
                fired = False
                def replace(source, destination, *args, **kwargs):
                    nonlocal fired
                    if not fired and Path(destination) == self.bin / 'atmd':
                        fired = True
                        raise error
                    return real_replace(source, destination, *args, **kwargs)
                with patch.object(atm_promotion.os, 'replace', side_effect=replace):
                    try:
                        result = self.in_process()
                    except (Exception, KeyboardInterrupt) as escaped:
                        self.fail(f'{type(escaped).__name__} escaped without recovery')
                self.assertNotEqual(result, 0)
                self.assertTrue(fired)
                self.assertEqual(self.pair_bytes(self.bin), self.old)
                self.assertEqual(self.records()[-1]['label'], 'old')

    def test_unexpected_recovery_exception_retains_backup_and_reports_both(self):
        import atm_promotion
        self.call()
        self.make_pair(self.source, 'third')
        real_run = subprocess.run
        def run(*args, **kwargs):
            if self.pair_bytes(self.bin) == self.new:
                raise AttributeError('injected recovery error')
            return real_run(*args, **kwargs)
        self.modes.write_text('{"third":"failure"}')
        errors = io.StringIO()
        with patch.object(atm_promotion.subprocess, 'run', side_effect=run), \
             patch.dict(os.environ, self.env, clear=True), \
             patch.object(sys, 'argv', ['tool', *self.args('install')]), \
             contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
            try:
                result = atm_promotion.main('install')
            except AttributeError:
                self.fail('unexpected recovery error escaped without reporting both failures')
        self.assertNotEqual(result, 0)
        self.assertIn('promotion failed:', errors.getvalue())
        self.assertIn('recovery failed: injected recovery error', errors.getvalue())
        self.assertEqual(self.pair_bytes(self.previous()), self.new)
        self.modes.write_text('{}')
        self.call('rollback')
        self.assertEqual(self.pair_bytes(self.bin), self.new)

    def test_timeout_restores_old_pair_and_runs_old_setup(self):
        import atm_promotion
        real_run = subprocess.run
        def timeout_once(*args, **kwargs):
            if self.pair_bytes(self.bin) == self.new:
                raise subprocess.TimeoutExpired(args[0], 60)
            return real_run(*args, **kwargs)
        with patch.object(atm_promotion.subprocess, 'run', side_effect=timeout_once):
            self.assertNotEqual(self.in_process(), 0)
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.assertEqual([r['label'] for r in self.records()], ['old'])

    def test_missing_nonexecutable_or_symlinked_input_refuses_before_setup(self):
        for directory in (self.bin, self.source):
            for name in ('atm', 'atmd'):
                for damage in ('missing', 'mode', 'symlink'):
                    with self.subTest(directory=directory.name, name=name, damage=damage):
                        path = directory / name
                        original = path.read_bytes(), path.stat().st_mode
                        if damage == 'mode':
                            path.chmod(0o600)
                        else:
                            path.unlink()
                            if damage == 'symlink':
                                path.symlink_to(self.bin / 'unrelated')
                        self.call(ok=False)
                        self.assertEqual(self.records(), [])
                        if path.is_symlink(): path.unlink()
                        path.write_bytes(original[0]); path.chmod(original[1])

    def test_required_arguments_overlap_and_noncanonical_directories_refuse(self):
        for args in ([], ['--socket', self.env['ATM_SOCKET']], ['--bin-dir', str(self.bin)],
                     ['--bin-dir', str(self.bin), '--socket', self.env['ATM_SOCKET'], '--from-bin', str(self.bin)]):
            self.call(args=args, ok=False)
        alias = self.root / 'alias'
        alias.symlink_to(self.bin, target_is_directory=True)
        self.call(args=['--bin-dir', str(alias), '--socket', self.env['ATM_SOCKET'],
                        '--from-bin', str(self.source)], ok=False)
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.assertEqual(self.records(), [])

    def test_missing_incomplete_or_malformed_previous_refuses(self):
        self.call('rollback', ok=False)
        self.call()
        previous = self.previous()
        (previous / 'atmd').unlink()
        self.call('rollback', ok=False)
        self.assertEqual(self.pair_bytes(self.bin), self.new)
        marker = self.bin / '.atm-promotion/previous.json'
        for content in ('not json', '{"pair":"../../source"}'):
            marker.write_text(content)
            self.call('rollback', ok=False)
        self.assertEqual([r['label'] for r in self.records()], ['new'])

    def test_lock_and_metadata_symlinks_refuse_without_changes(self):
        self.call()
        meta = self.bin / '.atm-promotion'
        with (meta / 'lock').open('r') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.call('rollback', ok=False)
        for relative in ('lock', 'previous.json'):
            path = meta / relative
            data = path.read_bytes()
            path.unlink(); path.symlink_to(self.bin / 'unrelated')
            self.call('rollback', ok=False)
            path.unlink(); path.write_bytes(data); path.chmod(0o600)
        self.assertEqual(self.pair_bytes(self.bin), self.new)
        self.assertEqual((self.bin / 'unrelated').read_text(), 'keep')

    def test_symlinked_metadata_directory_refuses_without_writing_target(self):
        target = self.root / 'metadata-target'
        target.mkdir(mode=0o700)
        (self.bin / '.atm-promotion').symlink_to(target, target_is_directory=True)
        self.call(ok=False)
        self.assertEqual(list(target.iterdir()), [])
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.assertEqual(self.records(), [])

    def test_wrappers_do_not_write_bytecode_without_environment_guard(self):
        env = {k: v for k, v in self.env.items() if not k.startswith('PYTHON')}
        for name in ('atm-promote', 'atm-rollback'):
            with self.subTest(name=name):
                kit = self.root / name
                kit.mkdir()
                shutil.copy2(SCRIPTS / 'atm_promotion.py', kit)
                shutil.copy2(SCRIPTS / name, kit)
                result = self.command([sys.executable, kit / name, '--help'], env=env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(list(kit.rglob('*.pyc')), [])

    def test_existing_socket_refuses_without_connecting(self):
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(self.env['ATM_SOCKET']); listener.listen(); listener.setblocking(False)
            self.call(ok=False)
            with self.assertRaises(BlockingIOError): listener.accept()
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.assertEqual(self.records(), [])

    def child(self, executable, env, *args):
        # Both holders echo pipe input to signal readiness and exit on stdin EOF.
        process = subprocess.Popen([str(executable), *args], env=env, stdin=subprocess.PIPE,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        def cleanup():
            process.stdin.close()
            self.assertEqual(process.wait(timeout=30), 0)
            process.stdout.close(); process.stderr.close()
        self.addCleanup(cleanup)
        process.stdin.write(b'ready\n'); process.stdin.flush()
        self.assertEqual(process.stdout.readline(), b'ready\n')
        return process

    def installed_child(self, env):
        # A renamed multi-call cat can refuse to start; the running Python is portable.
        executable = self.bin / 'atmd'
        shutil.copy2(sys.executable, executable)
        process = self.child(executable, env, '-I', '-S', '-c',
                             'import sys\nfor line in sys.stdin.buffer:\n'
                             '    sys.stdout.buffer.write(line); sys.stdout.buffer.flush()')
        proc = Path('/proc') / str(process.pid)
        self.assertEqual(os.readlink(proc / 'exe'), str(executable))
        self.assertEqual((proc / 'comm').read_text().strip(), 'atmd')
        self.assertEqual((proc / 'cmdline').read_bytes().split(b'\0')[0], os.fsencode(executable))
        return process

    def test_running_installed_binary_refuses_but_foreign_process_does_not(self):
        process = self.installed_child(dict(self.env, ATM_SOCKET=str(self.root / 'other.sock')))
        self.call(ok=False)
        self.assertIsNone(process.poll())
        process.stdin.close(); process.wait(timeout=30)
        (self.bin / 'atmd').write_bytes(self.old['atmd'][0]); (self.bin / 'atmd').chmod(0o755)
        foreign = self.child('/bin/cat', dict(self.env, ATM_SOCKET=str(self.root / 'foreign.sock')))
        self.call()
        self.assertIsNone(foreign.poll())

    def test_inaccessible_unrelated_process_is_ignored_but_possible_atm_refuses(self):
        import atm_promotion
        foreign = self.child('/bin/cat', dict(self.env, ATM_SOCKET=str(self.root / 'foreign.sock')))
        real_readlink = os.readlink
        denied = Path(f'/proc/{foreign.pid}/exe')
        def readlink(path, *args, **kwargs):
            if Path(path) == denied:
                raise PermissionError('procfs hidden')
            return real_readlink(path, *args, **kwargs)
        with patch.object(atm_promotion.os, 'readlink', side_effect=readlink):
            self.assertEqual(self.in_process(), 0)
        relevant = self.installed_child(dict(self.env, ATM_SOCKET=str(self.root / 'other.sock')))
        denied = Path(f'/proc/{relevant.pid}/exe')
        with patch.object(atm_promotion.os, 'readlink', side_effect=readlink):
            self.assertNotEqual(self.in_process(), 0)
        self.assertIsNone(relevant.poll())

    def nondumpable_child(self):
        return self.child(sys.executable, dict(self.env, ATM_SOCKET=str(self.root / 'foreign.sock')),
                          '-I', '-S', '-c', 'import ctypes, sys\n'
                          'assert ctypes.CDLL(None).prctl(4, 0, 0, 0, 0) == 0\n'
                          'for line in sys.stdin.buffer:\n'
                          '    sys.stdout.buffer.write(line); sys.stdout.buffer.flush()')

    def quiescent_child(self, child):
        import atm_promotion
        pairs = self.root / 'empty-pairs'
        pairs.mkdir(mode=0o700, exist_ok=True)
        real_iterdir = Path.iterdir
        def iterdir(path):
            # Scope enumeration only; all reads of the owned child's procfs are real.
            if path == Path('/proc'):
                return iter((Path('/proc') / str(child.pid),))
            return real_iterdir(path)
        with patch.object(Path, 'iterdir', iterdir):
            return atm_promotion.quiescent(self.bin, Path(self.env['ATM_SOCKET']), pairs)

    # Treating every denied/empty identity as live incorrectly blocks a dead child.
    def test_unreaped_nondumpable_zombie_does_not_block_promotion(self):
        process = self.nondumpable_child()
        proc = Path('/proc') / str(process.pid)
        process.stdin.close()
        os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOWAIT)
        self.assertTrue(proc.exists())
        self.assertEqual(proc.stat().st_uid, os.getuid())
        fields = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
        self.assertEqual((fields[0], fields[17]), ('Z', '1'))
        self.assertEqual((proc / 'cmdline').read_bytes(), b'')
        with self.assertRaises(PermissionError):
            os.readlink(proc / 'exe')
        self.assertIsNone(self.quiescent_child(process))

    # An exit exemption must never admit a live empty, named or target-argv identity.
    def test_inaccessible_live_identities_still_refuse(self):
        import atm_promotion
        process = self.nondumpable_child()
        proc = Path('/proc') / str(process.pid)
        real_bytes, real_text = Path.read_bytes, Path.read_text
        for label, command, name in (('empty', b'', 'foreign'),
                                     ('comm', b'/usr/bin/python3\0', 'atmd'),
                                     ('target', os.fsencode(self.bin / 'atm') + b'\0', 'foreign'),
                                     ('basename', b'atm\0', 'foreign')):
            with self.subTest(identity=label):
                def read_bytes(path, *args, **kwargs):
                    return command if path == proc / 'cmdline' else real_bytes(path, *args, **kwargs)
                def read_text(path, *args, **kwargs):
                    return name if path == proc / 'comm' else real_text(path, *args, **kwargs)
                with patch.object(Path, 'read_bytes', read_bytes), patch.object(Path, 'read_text', read_text):
                    with self.assertRaisesRegex(atm_promotion.Refused, 'cannot inspect possible ATM process'):
                        self.quiescent_child(process)
        self.assertIsNone(process.poll())

    # Only a valid Z / 1 permits exit; neither a zombie leader nor bad state does.
    def test_inaccessible_exit_exemption_requires_valid_single_thread_zombie(self):
        import atm_promotion
        process = self.nondumpable_child()
        proc = Path('/proc') / str(process.pid)
        real_bytes, real_text = Path.read_bytes, Path.read_text
        fields = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
        # Synthetic mutations of the real stat, including a legal comm with spaces/parentheses.
        fields[0], fields[17] = 'Z', '1'
        prefix = f'{process.pid} (odd ) process name) '
        valid = prefix + ' '.join(fields)
        cases = [('zombie', valid, True),
                 ('leader with worker', prefix + ' '.join([*fields[:17], '2', *fields[18:]]), False)]
        for state, threads in (('S', '1'), ('Z', '0'), ('Z', 'unknown')):
            changed = list(fields)
            changed[0], changed[17] = state, threads
            cases.append((f'{state}/{threads}', prefix + ' '.join(changed), False))
        for value in ('not-a-number', '--1', '١'):
            malformed = list(fields)
            malformed[5] = value
            cases.append((f'bad numeric field: {value}', prefix + ' '.join(malformed), False))
        cases += [('truncated', prefix + ' '.join(fields[:17]), False),
                  ('missing state', '', False),
                  ('wrong pid', '0 (foreign) ' + ' '.join(fields), False),
                  ('missing delimiter', f'{process.pid} (foreign ' + ' '.join(fields), False),
                  ('denied', PermissionError('stat hidden'), False),
                  ('gone', FileNotFoundError('process gone'), True),
                  ('exited', ProcessLookupError('process gone'), True)]
        def read_bytes(path, *args, **kwargs):
            return b'' if path == proc / 'cmdline' else real_bytes(path, *args, **kwargs)
        for label, raw, exited in cases:
            with self.subTest(state=label):
                def read_text(path, *args, **kwargs):
                    if path == proc / 'stat':
                        if isinstance(raw, Exception):
                            raise raw
                        return raw
                    return real_text(path, *args, **kwargs)
                with patch.object(Path, 'read_bytes', read_bytes), patch.object(Path, 'read_text', read_text):
                    if exited:
                        self.assertIsNone(self.quiescent_child(process))
                    else:
                        with self.assertRaisesRegex(atm_promotion.Refused, 'cannot inspect possible ATM process'):
                            self.quiescent_child(process)
        self.assertIsNone(process.poll())

    # Actual exit at the final lookup must accept both a held zombie and a reaped PID.
    def test_exit_during_inaccessible_state_recheck_is_accepted(self):
        for reap in (False, True):
            with self.subTest(reaped=reap):
                process = self.nondumpable_child()
                proc = Path('/proc') / str(process.pid)
                real_bytes, real_text = Path.read_bytes, Path.read_text
                def read_bytes(path, *args, **kwargs):
                    return b'' if path == proc / 'cmdline' else real_bytes(path, *args, **kwargs)
                def read_text(path, *args, **kwargs):
                    if path == proc / 'stat':
                        process.stdin.close()
                        if reap:
                            process.wait(timeout=30)
                        else:
                            os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOWAIT)
                    return real_text(path, *args, **kwargs)
                with patch.object(Path, 'read_bytes', read_bytes), patch.object(Path, 'read_text', read_text):
                    self.assertIsNone(self.quiescent_child(process))
                if reap:
                    self.assertFalse(proc.exists())
                else:
                    self.assertEqual((proc / 'stat').read_text().rsplit(')', 1)[1].split()[0], 'Z')

    def test_live_pid_reuse_at_inaccessible_state_recheck_still_refuses(self):
        import atm_promotion
        process = self.nondumpable_child()
        replacement = self.nondumpable_child()
        proc = Path('/proc') / str(process.pid)
        real_bytes, real_text = Path.read_bytes, Path.read_text
        def read_bytes(path, *args, **kwargs):
            return b'' if path == proc / 'cmdline' else real_bytes(path, *args, **kwargs)
        def read_text(path, *args, **kwargs):
            if path == proc / 'stat':
                process.stdin.close()
                process.wait(timeout=30)
                raw = real_text(Path('/proc') / str(replacement.pid) / 'stat')
                # Synthetic PID reuse: a real live replacement's stat under the old PID.
                return str(process.pid) + raw.removeprefix(str(replacement.pid))
            return real_text(path, *args, **kwargs)
        with patch.object(Path, 'read_bytes', read_bytes), patch.object(Path, 'read_text', read_text):
            with self.assertRaisesRegex(atm_promotion.Refused, 'cannot inspect possible ATM process'):
                self.quiescent_child(process)
        self.assertFalse(proc.exists())
        self.assertIsNone(replacement.poll())

    def test_exiting_transition_requires_kernel_exit_and_the_same_identity(self):
        # The private peer probe observed empty argv with R/1 and PF_EXITING before Z/1.
        # Supply that first snapshot deterministically; permission denial and exit are real.
        import atm_promotion
        real_bytes, real_text, real_poll = Path.read_bytes, Path.read_text, select.poll
        unqualified = ('not exiting', 'not running', 'two threads', 'invalid flags', 'missing start', 'old fd')
        for outcome in (*unqualified, 'zombie', 'reaped', 'changed start', 'reused after wait',
                        'still live', 'wait failed', 'no event', 'HUP only', 'IN plus ERR', 'wrong fd', 'IN plus HUP'):
            with self.subTest(outcome=outcome):
                process = self.nondumpable_child()
                proc = Path('/proc') / str(process.pid)
                prefix, _, tail = real_text(proc / 'stat').rpartition(')')
                replacement = prefix + ') Z ' + ' '.join(tail.split()[1:])
                first = True; waits = []

                def read_bytes(path, *args, **kwargs):
                    return b'' if path == proc / 'cmdline' else real_bytes(path, *args, **kwargs)

                def read_text(path, *args, **kwargs):
                    nonlocal first
                    if path != proc / 'stat':
                        return real_text(path, *args, **kwargs)
                    # PID reuse: the numeric path shows a replacement, but the pidfd
                    # still refers to our reaped child. Even start ticks can coincide.
                    if not first and outcome in ('old fd', 'reused after wait'):
                        if outcome == 'reused after wait': process.wait(timeout=30)
                        return replacement
                    head, _, tail = real_text(path, *args, **kwargs).rpartition(')'); fields = tail.split()
                    if first:
                        first = False
                        fields[0] = 'S' if outcome == 'not running' else 'R'
                        if outcome != 'not exiting':
                            fields[6] = str(int(fields[6]) | 4)
                        if outcome == 'two threads': fields[17] = '2'
                        if outcome == 'invalid flags': fields[6] = '-1'
                        if outcome == 'missing start': fields = fields[:19]
                        if outcome not in ('still live', 'wait failed'):
                            process.stdin.close()
                            if outcome == 'old fd': process.wait(timeout=30)
                            else: os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOWAIT)
                    elif outcome == 'changed start':
                        fields[19] = str(int(fields[19]) + 1)
                    return head + ') ' + ' '.join(fields)

                class Wait:
                    def register(w, fd, mask):
                        self.assertIn(f'Pid:\t{process.pid}', real_text(Path(f'/proc/self/fdinfo/{fd}')).splitlines())
                        self.assertEqual(mask, select.POLLIN)
                        w.fd = fd

                    def poll(w, timeout):
                        waits.append(timeout)
                        fd = w.fd
                        if outcome == 'wait failed': raise ProcessLookupError()
                        if outcome == 'reaped': process.wait(timeout=30)
                        events = {'no event': [], 'HUP only': [(fd, select.POLLHUP)],
                                  'IN plus ERR': [(fd, select.POLLIN | select.POLLERR)],
                                  'wrong fd': [(fd + 1, select.POLLIN)],
                                  'IN plus HUP': [(fd, select.POLLIN | select.POLLHUP)]}
                        if outcome in events: return events[outcome]
                        poll = real_poll(); poll.register(fd, select.POLLIN)
                        return poll.poll(timeout)

                with patch.object(select, 'poll', Wait), patch.object(Path, 'read_bytes', read_bytes), \
                        patch.object(Path, 'read_text', read_text):
                    if outcome in ('zombie', 'reaped', 'IN plus HUP'):
                        self.assertIsNone(self.quiescent_child(process))
                    else:
                        with self.assertRaisesRegex(atm_promotion.Refused, 'cannot inspect possible ATM process'):
                            self.quiescent_child(process)
                self.assertEqual(waits, [] if outcome in unqualified else [1000])
                if outcome == 'still live': self.assertIsNone(process.poll())

    def test_no_pidfd_support_preserves_absent_and_zombie_proofs_only(self):
        import atm_promotion
        def unsupported(pid):
            raise OSError(errno.ENOSYS, 'pidfd_open unsupported')
        for api in (SimpleNamespace(), SimpleNamespace(pidfd_open=unsupported)):
            with self.subTest(api=api):
                child = self.nondumpable_child()
                path = Path('/proc') / str(child.pid)
                head, _, tail = (path / 'stat').read_text().rpartition(')'); fields = tail.split()
                fields[0] = 'R'; fields[6] = str(int(fields[6]) | 4)
                with patch.object(atm_promotion, 'os', api):
                    with patch.object(Path, 'read_text', return_value=head + ') ' + ' '.join(fields)):
                        self.assertFalse(atm_promotion.proven_exited(path))
                    child.stdin.close(); os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOWAIT)
                    self.assertTrue(atm_promotion.proven_exited(path))
                    child.wait(timeout=30)
                    self.assertTrue(atm_promotion.proven_exited(path))

    def test_matching_socket_environment_refuses_without_signaling_process(self):
        process = self.child('/bin/cat', self.env)
        self.call(ok=False)
        self.assertIsNone(process.poll())
        self.assertEqual(self.pair_bytes(self.bin), self.old)

    def test_copy_or_second_rename_failure_restores_both_and_reruns_setup(self):
        import atm_promotion
        for fault in ('copy', 'rename'):
            with self.subTest(fault=fault):
                real_copy, real_replace = shutil.copy2, os.replace
                fired = False
                def copy(source, destination, *args, **kwargs):
                    nonlocal fired
                    if not fired and Path(source) == self.source / 'atmd':
                        fired = True
                        raise OSError('injected source copy failure')
                    return real_copy(source, destination, *args, **kwargs)
                def replace(source, destination, *args, **kwargs):
                    nonlocal fired
                    if not fired and Path(destination) == self.bin / 'atmd':
                        fired = True
                        raise OSError('injected second rename failure')
                    return real_replace(source, destination, *args, **kwargs)
                with patch.object(atm_promotion.shutil, 'copy2', side_effect=copy if fault == 'copy' else real_copy), \
                     patch.object(atm_promotion.os, 'replace', side_effect=replace if fault == 'rename' else real_replace):
                    self.assertNotEqual(self.in_process(), 0)
                self.assertTrue(fired)
                self.assertEqual(self.pair_bytes(self.bin), self.old)
                self.assertEqual(self.pair_bytes(self.previous()), self.old)
                self.assertEqual(self.records()[-1]['label'], 'old')
                self.assertEqual(list(self.bin.glob('.atm-stage-*')), [])

    def test_failed_backup_does_not_replace_previous_or_installed_files(self):
        import atm_promotion
        self.call()
        previous = (self.bin / '.atm-promotion/previous.json').read_bytes()
        self.make_pair(self.source, 'third')
        real_copy = shutil.copy2
        def copy(source, destination, *args, **kwargs):
            if Path(source) == self.bin / 'atmd':
                raise OSError('injected backup failure')
            return real_copy(source, destination, *args, **kwargs)
        with patch.object(atm_promotion.shutil, 'copy2', side_effect=copy):
            self.assertNotEqual(self.in_process(), 0)
        self.assertEqual((self.bin / '.atm-promotion/previous.json').read_bytes(), previous)
        self.assertEqual(self.pair_bytes(self.bin), self.new)
        self.assertEqual([r['label'] for r in self.records()], ['new'])

    def test_rollback_repairs_accepted_interrupted_rename_window(self):
        self.call()
        # Model SIGKILL after only atm was replaced: previous remains complete,
        # and the staged atmd file has not yet been renamed into place.
        (self.bin / 'atmd').write_bytes(self.old['atmd'][0])
        staged = self.bin / '.atm-stage-interrupted'
        shutil.copy2(self.source / 'atmd', staged)
        marker = self.bin / '.atm-promotion/previous.json'
        previous = marker.read_bytes()
        mixed = self.pair_bytes(self.bin)
        result = self.call(ok=False)
        self.assertIn('interrupted promotion', result.stderr)
        self.assertIn('atm-rollback', result.stderr)
        self.assertEqual(marker.read_bytes(), previous)
        self.assertEqual(self.pair_bytes(self.bin), mixed)
        self.assertTrue(staged.exists())
        self.call('rollback')
        self.assertEqual(self.pair_bytes(self.bin), self.old)
        self.assertEqual(self.pair_bytes(self.previous()), self.old)
        self.assertEqual(list(self.bin.glob('.atm-stage-*')), [])


class PromotionRealSetup(Sealed):
    def setUp(self):
        super().setUp()
        self.bin = self.root / 'bin'
        self.source = self.root / 'source'
        self.bin.mkdir(); self.source.mkdir()
        strip = shutil.which('strip', path=self.env['PATH'])
        self.assertIsNotNone(strip, 'GNU strip (binutils) is required on the sealed PATH for real promotion tests')
        for name in ('atm', 'atmd'):
            binary = os.environ.get('CANDIDATE_TEST_' + name.upper())
            self.assertTrue(binary and Path(binary).is_file(), 'Cargo-built CANDIDATE_TEST_' + name.upper() + ' required')
            # Strip once into the private fixture; leave Cargo's binaries intact.
            installed = self.bin / name
            result = self.command([strip, '--strip-debug', '-o', installed, '--', binary])
            self.assertEqual(result.returncode, 0, f'strip {name}: {result.stdout}{result.stderr}')
            shutil.copymode(binary, installed)
            shutil.copy2(installed, self.source / name)
        # Same build, distinct modes: exercise real setup without a no-op promotion.
        (self.source / 'atm').chmod(0o751)
        for harness in ('.claude', '.codex', '.pi/agent'):
            (self.home / harness).mkdir(parents=True)
        (self.home / '.claude/settings.json').write_text('{"keep":"claude"}')
        (self.home / '.codex/hooks.json').write_text('{"keep":"codex"}')
        (self.home / '.pi/agent/settings.json').write_text('{"packages":["keep-package"]}')

    def call(self, rollback=False, ok=True):
        script = 'atm-rollback' if rollback else 'atm-promote'
        args = ['--bin-dir', self.bin, '--socket', self.env['ATM_SOCKET']]
        if not rollback: args += ['--from-bin', self.source]
        result = self.command([sys.executable, SCRIPTS / script, *args])
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result

    def assert_assets(self):
        repo = SCRIPTS.parent
        for name in ('atm-hook', 'atm-codex-hook'):
            self.assertEqual((self.home / '.local/bin' / name).read_bytes(),
                             (repo / 'crates/atm/scripts' / name).read_bytes())
        for name in ('package.json', 'extensions/pi-atm.ts'):
            self.assertEqual((self.home / '.pi/agent/packages/pi-atm' / name).read_bytes(),
                             (repo / 'crates/atm/assets/pi-atm' / name).read_bytes())
        for harness in ('.claude', '.codex', '.pi/agent'):
            for skill in ('atm-implement', 'atm-coordinate'):
                self.assertEqual((self.home / harness / 'skills' / skill / 'SKILL.md').read_bytes(),
                                 (repo / 'crates/atm/assets/atm-skills' / skill / 'SKILL.md').read_bytes())
        self.assertEqual(json.loads((self.home / '.claude/settings.json').read_text())['keep'], 'claude')
        self.assertEqual(json.loads((self.home / '.codex/hooks.json').read_text())['keep'], 'codex')
        self.assertEqual(json.loads((self.home / '.pi/agent/settings.json').read_text())['packages'],
                         ['keep-package', 'packages/pi-atm'])

    def test_real_setup_does_not_connect_to_selected_listening_socket(self):
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(self.env['ATM_SOCKET']); listener.listen(); listener.setblocking(False)
            result = self.command([self.bin / 'atm', 'setup'])
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assert_assets()
            with self.assertRaises(BlockingIOError): listener.accept()

    def test_real_setup_refreshes_assets_on_promotion_and_rollback(self):
        self.call()
        self.assert_assets()
        # Force rollback to demonstrate asset refresh, not merely presence.
        (self.home / '.pi/agent/packages/pi-atm/extensions/pi-atm.ts').write_text('stale')
        self.call(rollback=True)
        self.assert_assets()
        self.assertFalse(Path(self.env['ATM_SOCKET']).exists())
        self.assertFalse((self.root / 'state/atmd.pid').exists())

    def test_running_real_installed_daemon_refuses_without_signaling(self):
        endpoint = self.root / 'running.sock'
        env = dict(self.env, ATM_SOCKET=str(endpoint))
        Path(env['TMUX_TMPDIR']).mkdir()
        with (self.root / 'daemon.log').open('w+') as log:
            process = subprocess.Popen([str(self.bin / 'atmd'), 'start'], env=env, stdout=log, stderr=log)
            try:
                deadline = time.monotonic() + 30
                while not endpoint.exists():
                    self.assertIsNone(process.poll(), 'daemon exited before ready')
                    self.assertLess(time.monotonic(), deadline, 'daemon socket readiness timed out')
                    time.sleep(.02)  # bounded readiness condition, not a settling delay
                result = self.call(ok=False)
                self.assertIn('running', result.stderr)
                self.assertIsNone(process.poll())
            finally:
                if process.poll() is None:
                    self.assertEqual(Path(f'/proc/{process.pid}/exe').resolve(), self.bin / 'atmd')
                    self.assertIn(('ATM_SOCKET=' + str(endpoint)).encode(),
                                  Path(f'/proc/{process.pid}/environ').read_bytes().split(b'\0'))
                    process.terminate()
                    process.wait(timeout=30)


class PromotionSetupDiagnostics(Sealed):
    def test_real_skill_failure_is_not_reported_as_success(self):
        import atm_promotion
        binary = os.environ.get('CANDIDATE_TEST_ATM')
        self.assertTrue(binary and Path(binary).is_file(), 'Cargo-built CANDIDATE_TEST_ATM required')
        bin_dir = self.root / 'bin'
        bin_dir.mkdir()
        (bin_dir / 'atm').symlink_to(Path(binary).resolve(strict=True))
        skills = self.home / '.claude/skills'
        skills.mkdir(parents=True)
        (skills / '.atm-staging').write_text('block')

        # Real setup exits zero with a diagnostic. Test its interpretation here;
        # the pair-level tests cover restoration and failed recovery separately.
        output = io.StringIO()
        with patch.dict(os.environ, self.env, clear=True), contextlib.redirect_stdout(output):
            with self.assertRaisesRegex(atm_promotion.Refused, r'atm setup failed \(exit 0\)'):
                atm_promotion.setup(bin_dir, Path(self.env['ATM_SOCKET']))
        self.assertIn(f'Installing atm skills to {skills}... failed:', output.getvalue())


if __name__ == '__main__':
    unittest.main()
