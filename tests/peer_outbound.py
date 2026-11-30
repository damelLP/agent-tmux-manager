"""Real daemon + private tmux, no peer link or model harness."""
from pathlib import Path
import json
import os
import shlex
import subprocess as sp
import sys
import time

from peer_pair import certs, environment, rpc, seed, start_daemon, wait_for


def check(bin_dir, root):
    pins = certs(root)
    env = environment(root)
    for key in ('HOME', 'XDG_STATE_HOME', 'XDG_CONFIG_HOME', 'TMPDIR', 'TMUX_TMPDIR', 'PATH'):
        Path(env[key]).mkdir()
    (root / 's').mkdir()
    (root / 'bin/tmux').symlink_to('/usr/bin/tmux')
    env['ATM_TMUX_SOCKET'] = 'u3-outbound'
    env['LANG'] = 'C.UTF-8'
    Path(env['ATM_PEER_CONFIG']).write_text(f'''host = "alpha"
peer_host = "beta"
bind = "100.88.29.1:45670"
peer = "100.88.29.2:45670"
certificate = "{root}/alpha.pem"
private_key = "{root}/alpha.key"
ca = "{root}/ca.pem"
peer_sha256 = "{pins['beta']}"
''')
    tmux = ['/usr/bin/tmux', '-L', env['ATM_TMUX_SOCKET'], '-f', '/dev/null']

    def run_tmux(*args):
        return sp.run([*tmux, *args], env=env, check=True, text=True,
                      timeout=5, capture_output=True).stdout.strip()

    driver = shlex.join([sys.executable, '-B', str(Path(__file__).resolve()), 'inside',
                         str(root), str(bin_dir / 'atm')])
    run_tmux('new-session', '-d', '-s', 'u3', driver)
    try:
        pane, pane_pid = run_tmux('list-panes', '-a', '-F', '#{pane_id} #{pane_pid}').split()
        run_tmux('set-option', '-p', '-t', pane, '@atm-agent', 'same/worker')
        inner_pid = wait_for(lambda: (root / 'pid').read_text() if (root / 'pid').exists() else None)
        print(f'tmux {run_tmux("-V")}: pane {pane}, pane PID {pane_pid}, caller PID {inner_pid}', flush=True)
        seed(root, ['worker', 'other'])
        with (root / 'state/log/events/00000001.jsonl').open('a') as log:
            log.write(json.dumps(dict(seq=4, ts='2026-01-15T12:00:00Z', kind='agent.pane_created',
                                      body=dict(agent_id='same/worker', pane=pane))) + '\n')
        with start_daemon(bin_dir, root, env) as sock:
            wait_for(lambda: rpc(sock, 'peer.seats').get('result'))
            valid = dict(host='beta', to='same/other', body='offline note')
            response = rpc(sock, 'peer.send', valid)
            print('unbound:', response, flush=True)
            assert response.get('error', {}).get('code') == 'refused', response
            extra = rpc(sock, 'peer.send', valid | {'from': 'same/worker'})
            assert extra.get('error', {}).get('code') == 'invalid_params', extra
            wrong_host = rpc(sock, 'peer.send', valid | {'host': 'alpha'})
            assert wrong_host.get('error', {}).get('code') == 'refused', wrong_host
            (root / 'go').touch()
            wait_for(lambda: (root / 'out').exists())
            response = json.loads((root / 'out').read_text())
            print('bound pane:', response, flush=True)
            assert response.get('result') == {'id': 1}, (response, rpc(sock, 'agent.list'))
            assert rpc(sock, 'agent.list').get('error') is None
            inbox = rpc(sock, 'msg.inbox', {'for': 'same/other'})['result']['messages']
            assert all(row['content']['body'] != 'offline note' for row in inbox), inbox
        with start_daemon(bin_dir, root, env) as sock:
            wait_for(lambda: rpc(sock, 'peer.seats').get('result'))
            (root / 'again').touch()
            wait_for(lambda: (root / 'out2').exists())
            response = json.loads((root / 'out2').read_text())
            print('same bound pane, CLI after restart:', response, flush=True)
            assert response['exit'] == 0 and response['stdout'].strip() == '2 queued', response
            assert response['reply_exit'] != 0 and 'own peer inbox ID' in response['reply_stderr'], response
        notes = [json.loads(line) for path in sorted((root / 'state/peer-outbound/log/events').glob('*.jsonl'))
                 for line in path.read_text().splitlines()]
        assert [item['seq'] for item in notes] == [1, 2], notes
        assert [item['body']['from'] for item in notes] == ['same/worker'] * 2, notes
        assert [item['body']['body'] for item in notes] == ['offline note'] * 2, notes
    except Exception:
        if (root / 'atmd.log').exists():
            print((root / 'atmd.log').read_text(), file=sys.stderr)
        raise
    finally:
        run_tmux('kill-server')


if __name__ == '__main__' and sys.argv[1] == 'inside':
    root = Path(sys.argv[2])
    (root / 'pid').write_text(str(os.getpid()))
    for gate, output in [('go', 'out'), ('again', 'out2')]:
        wait_for((root / gate).exists, 15)
        if gate == 'go':
            response = rpc(root / 's/atm.sock', 'peer.send', dict(host='beta', to='same/other', body='offline note'))
        else:
            cli = sp.run([sys.argv[3], 'peer', 'send', 'beta:same/other', '--body', 'offline note'],
                         timeout=10, capture_output=True, text=True)
            reply = sp.run([sys.argv[3], 'peer', 'reply', 'm1', '--body', 'no unsafe fallback'],
                           timeout=10, capture_output=True, text=True)
            response = dict(exit=cli.returncode, stdout=cli.stdout, stderr=cli.stderr,
                            reply_exit=reply.returncode, reply_stderr=reply.stderr)
        temp = root / (output + '.tmp')
        temp.write_text(json.dumps(response))
        temp.rename(root / output)
    time.sleep(15)  # Remain alive until the fixture stops the private tmux server.
