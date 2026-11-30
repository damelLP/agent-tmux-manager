"""Actual atm note/inbox/reply via two sealed atmds and named tmux panes."""
import contextlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess as sp
import sys
import time

from peer_pair import certs, daemon, row, rpc, running, seats, start_daemon, wait_for


def put(path, value):
    tmp = path.with_suffix('.tmp')
    tmp.write_text(json.dumps(value))
    tmp.rename(path)


class Seat:
    def __init__(self, root, cli):
        self.root = root
        self.cli = cli
        self.serial = 0

    @contextlib.contextmanager
    def start(self, env):
        env['ATM_TMUX_SOCKET'] = 'u3-mail'
        env['LANG'] = 'C.UTF-8'
        env['RUST_LOG'] = 'atmd::org::message_evidence=trace'
        (Path(env['PATH']) / 'tmux').symlink_to('/usr/bin/tmux')

        def tmux(*args):
            return sp.run(['/usr/bin/tmux', '-L', env['ATM_TMUX_SOCKET'], '-f', '/dev/null', *args],
                          env=env, timeout=5, check=True, text=True, capture_output=True).stdout.strip()

        driver = shlex.join([sys.executable, '-B', str(Path(__file__).resolve()), str(self.root), str(self.cli)])
        tmux('new-session', '-d', '-s', 'mail', driver)
        try:
            pane = tmux('list-panes', '-a', '-F', '#{pane_id}')
            tmux('set-option', '-p', '-t', pane, '@atm-agent', 'same/worker')
            with (self.root / 'state/log/events/00000001.jsonl').open('a') as log:
                log.write(json.dumps(dict(seq=3, ts='2026-01-15T12:00:00Z', kind='agent.pane_created',
                                          body=dict(agent_id='same/worker', pane=pane))) + '\n')
            wait_for((self.root / 'pane-ready').exists)
            print(f'{self.root.name}: {tmux("-V")} named seat same/worker on {pane}', flush=True)
            yield
        finally:
            tmux('kill-server')

    def run(self, *args):
        self.serial += 1
        path = self.root / f'out{self.serial}.json'
        put(self.root / f'cmd{self.serial}.json', args)
        wait_for(path.exists, 10)
        result = json.loads(path.read_text())
        assert result['code'] == 0, (args, result)
        return result['out'].strip()

    def rows(self):
        return json.loads(self.run('inbox', '--format', 'json'))['messages']

    def read(self, host, body, outbound=1):
        expected = {'host': host, 'from': 'same/worker', 'id': outbound}

        def received():
            return next((entry for entry in self.rows() if entry['content']['body'] == body), None)

        try:
            entry = wait_for(received, 7)
        except AssertionError as error:
            raise AssertionError(f'{self.root.name} never received queued note {body[:30]!r}') from error
        assert entry.get('origin') == expected, entry
        assert entry['content']['from'] == f'{host}:same/worker', entry
        message_id = entry['message_id']
        exact, = json.loads(self.run('inbox', '--id', message_id, '--format', 'json'))['messages']
        # Delivery progress can change across two reads of the same committed row.
        for field in ('message_id', 'origin', 'content'):
            assert entry[field] == exact[field], (field, entry, exact)
        text = self.run('inbox', '--id', message_id)
        assert f'{host}:same/worker' in text and body in text, text
        print(f'{self.root.name} inbox: {message_id}, {entry["content"]["from"]}, origin={entry["origin"]}', flush=True)
        return message_id


def journal(root):
    return [json.loads(line) for path in sorted(root.glob('log/events/*.jsonl'))
            for line in path.read_text().splitlines()]


def receipt(seat, outbound):
    return any(row['kind'] == 'peer.receipt' and row['body']['id'] == outbound and row['body']['accepted']
               for row in journal(seat.root / 'state/peer-outbound'))


def wakes(seat, host, outbound, *, log_name='atmd.log', start=0):
    log = re.sub(r'\x1b\[[0-9;]*m', '', (seat.root / log_name).read_text()[start:])
    return {(recipient, message_id, reference)
            for message_id, recipient, origin_host, origin_id, reference in re.findall(
                r'Guarded peer wake message_id=(\S+) recipient=(\S+) origin_host=(\S+) '
                r'origin_id=(\d+) reference="([^"\n]*)"', log)
            if (origin_host, int(origin_id)) == (host, outbound)}


def check(bin_dir, root):
    a, b = '100.88.29.1', '100.88.29.2'
    tun_a, tun_b = root / 'a.sock', root / 'b.sock'
    (root / 'link').touch()
    pins = certs(root)
    tun = ['unshare', '--net', '--', sys.executable, str(Path(__file__).with_name('peer_pair.py')), 'tun']
    with contextlib.ExitStack() as stack:
        ta = stack.enter_context(running([*tun, str(tun_a), str(tun_b), a]))
        tb = stack.enter_context(running([*tun, str(tun_b), str(tun_a), b]))
        wait_for(lambda: tun_a.exists() and tun_b.exists())
        sa, sb = Seat(root / 'A', bin_dir / 'atm'), Seat(root / 'B', bin_dir / 'atm')
        paths, active, configs = [], [], []
        for host, remote, local_ip, remote_ip, relay, seat in (
            ('alpha', 'beta', a, b, ta, sa), ('beta', 'alpha', b, a, tb, sb),
        ):
            daemon_group = stack.enter_context(contextlib.ExitStack())
            path, env = daemon_group.enter_context(daemon(
                bin_dir, root, seat.root, host, remote, local_ip, remote_ip, pins, ['worker'], relay.pid,
                prepare=lambda env, seat=seat: stack.enter_context(seat.start(env)),
            ))
            paths.append(path)
            active.append(daemon_group)
            configs.append(env)
        both = [row('alpha', 'worker'), row('beta', 'worker')]
        wait_for(lambda: all(seats(path, starting=True) == both for path in paths))
        printed = sa.run('peer', 'send', 'beta:same/worker', '--body', 'paired CLI note')
        print(f'A send: {printed}', flush=True)
        assert printed == '1 queued', printed
        received = sb.read('alpha', 'paired CLI note')
        printed = sb.run('peer', 'reply', received, '--body', 'paired CLI reply')
        print(f'B reply {received}: {printed}', flush=True)
        assert printed == '1 queued', printed
        sa.read('beta', 'paired CLI reply')
        wait_for(lambda: receipt(sa, 1) and receipt(sb, 1))

        # B dials A. Arm on this note's TLS 1.3 record size (JSON line,
        # one inner content type byte, 16-byte AEAD tag) and cut A's responses.
        body = 'paired CLI partition note ' + 'x' * 1250
        frame = {'type': 'send', 'id': 3, 'from': 'same/worker', 'to': 'same/worker', 'body': body}
        put(root / 'arm-return', len(json.dumps(frame, separators=(',', ':'))) + 18)
        printed = sb.run('peer', 'send', 'alpha:same/worker', '--body', body)
        assert printed == '3 queued', printed
        wait_for((root / 'mute-return').exists)
        accepted = sa.read('beta', body, outbound=3)
        assert not receipt(sb, 3), 'test failed to lose the positive receipt'
        local = rpc(paths[0], 'msg.send', {'to': 'same/worker', 'kind': 'note',
                                         'body': 'local note while link is cut'})
        assert local.get('result'), local
        assert any(row['content']['body'] == 'local note while link is cut' and 'origin' not in row
                   for row in sa.rows())
        print(f'return link muted, A committed {accepted}, B outbound 3 pending; local note available', flush=True)
        expected = ('same/worker', accepted, f'[{accepted}] Read: atm inbox --id {accepted}')
        try:
            wait_for(lambda: wakes(sa, 'beta', 3))
        except AssertionError as error:
            raise AssertionError('no guarded scheduler wake observed before receiver restart') from error
        active[0].close()
        old_log = 'atmd-before-restart.log'
        (sa.root / 'atmd.log').rename(sa.root / old_log)
        accept_wakes = wakes(sa, 'beta', 3, log_name=old_log)
        assert accept_wakes == {expected}, accept_wakes
        print(f'guarded scheduler wake before restart: {next(iter(accept_wakes))}', flush=True)
        active[0].enter_context(start_daemon(bin_dir, sa.root, configs[0], ta.pid))
        assert sa.read('beta', body, outbound=3) == accepted
        replay_wakes = wait_for(lambda: wakes(sa, 'beta', 3))
        assert replay_wakes == {expected}, replay_wakes
        assert not receipt(sb, 3)
        print(f'guarded scheduler wake after replay, before reconnect: {next(iter(replay_wakes))}', flush=True)
        (root / 'arm-return').unlink()
        (root / 'mute-return').unlink()
        wait_for(lambda: receipt(sb, 3))
        wait_for(lambda: all(seats(path, starting=True) == both for path in paths))
        rows = [r for r in sa.rows() if r.get('origin', {}).get('id') == 3]
        assert [r['message_id'] for r in rows] == [accepted], rows
        facts = [r for r in journal(sa.root / 'state')
                 if r['kind'] == 'msg.peer_received' and r['body']['origin']['id'] == 3]
        assert [f'm{r["seq"]}' for r in facts] == [accepted], facts
        outbound = journal(sb.root / 'state/peer-outbound')
        assert [r['seq'] for r in outbound if r['kind'] == 'peer.queued'] == [1, 3], outbound
        # Require a fresh scheduler observation after the retry/receipt, not
        # just a reread of the replay trace. A normal local event wakes the job.
        start = len((sa.root / 'atmd.log').read_text())
        later = rpc(paths[0], 'msg.send', {'to': 'same/worker', 'kind': 'note',
                                         'body': 'local note after reconnect'})
        assert later.get('result'), later
        reconnect_wakes = wait_for(lambda: wakes(sa, 'beta', 3, start=start))
        assert reconnect_wakes == {expected}, reconnect_wakes
        all_wakes = accept_wakes | wakes(sa, 'beta', 3)
        assert all_wakes == {expected}, all_wakes
        print(f'A restarted, original B ID 3 got a positive receipt; exactly one inbox ID {accepted}', flush=True)
        print(f'one distinct guarded scheduler wake through reconnect: {next(iter(all_wakes))}', flush=True)


if __name__ == '__main__':
    root, cli = Path(sys.argv[1]), sys.argv[2]
    assert os.environ.get('TMUX_PANE')
    (root / 'pane-ready').touch()
    serial = 0
    while True:
        serial += 1
        cmd = root / f'cmd{serial}.json'
        wait_for(cmd.exists, 60)
        result = sp.run([cli, *json.loads(cmd.read_text())], timeout=7, text=True, capture_output=True)
        put(root / f'out{serial}.json', dict(code=result.returncode, out=result.stdout, err=result.stderr))
        time.sleep(0.01)
