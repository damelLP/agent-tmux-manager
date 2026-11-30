#!/usr/bin/env python3
"""Two built atmds over two private Linux TUN interfaces. Run only in a seal.

The relay is test-only: unlinking `link` drops peer packets, not local RPC.
No tailscaled, tmux server, real keys, or network beyond the two TUNs.
"""
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import selectors
import socket
import ssl
import struct
import subprocess as sp
import sys
import tempfile
import time


def tls_record_size(packet):
    # This fixture sends its note in one IPv4 TCP packet. Match the outer TLS
    # application-record header, not TCP length (ClientHello can be larger).
    if len(packet) < 45 or packet[0] >> 4 != 4 or packet[9] != 6:
        return None
    tcp = (packet[0] & 15) * 4
    header = tcp + 12
    if header >= len(packet):
        return None
    payload = tcp + (packet[header] >> 4) * 4
    record = packet[payload:payload + 5]
    if len(record) == 5 and record[:3] == b'\x17\x03\x03':
        return int.from_bytes(record[3:], 'big')
    return None


def tun(local, remote, ip):
    assert os.readlink('/proc/self/ns/net') != os.environ['ATM_PAIR_DRIVER_NETNS']
    # Linux TUNSETIFF, IFF_TUN | IFF_NO_PI.
    with open('/dev/net/tun', 'r+b', buffering=0) as fd, socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as relay:
        fcntl.ioctl(fd, 0x400454ca, struct.pack('16sH', b'tailscale0', 0x1001))
        sp.run(['ip', 'addr', 'add', f'{ip}/24', 'dev', 'tailscale0'], check=True, timeout=5)
        sp.run(['ip', 'link', 'set', 'tailscale0', 'up'], check=True, timeout=5)
        # A range-eligible address on a different interface must be refused.
        sp.run(['ip', 'addr', 'replace', '100.88.29.99/32', 'dev', 'lo'], check=True, timeout=5)
        sp.run(['ip', 'link', 'set', 'lo', 'up'], check=True, timeout=5)
        relay.bind(str(local))
        relay.setblocking(False)
        os.set_blocking(fd.fileno(), False)
        with selectors.DefaultSelector() as sel:
            sel.register(fd, selectors.EVENT_READ)
            sel.register(relay, selectors.EVENT_READ)
            while True:
                for key, _ in sel.select():
                    if key.fileobj is fd:
                        packet = fd.read(65536)
                        # Mail test only: cut A's return path before this
                        # known encrypted note reaches A. No traffic leaves
                        # these two sealed TUNs and no TLS data is decrypted.
                        mute = local.with_name('mute-return')
                        arm = local.with_name('arm-return')
                        if local.name == 'b.sock' and not mute.exists():
                            try:
                                match_size = int(arm.read_text())
                            except FileNotFoundError:
                                match_size = 0
                            if tls_record_size(packet) == match_size:
                                print(f'fixture return cut on private B record ({match_size} bytes)', flush=True)
                                mute.touch()
                        if local.name == 'a.sock' and mute.exists():
                            continue
                        if local.with_name('link').exists():
                            with contextlib.suppress(FileNotFoundError, BlockingIOError):
                                relay.sendto(packet, str(remote))
                    else:
                        with contextlib.suppress(BlockingIOError):
                            fd.write(relay.recv(65536))


def wait_for(predicate, seconds=10):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        result = predicate()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(f'condition did not hold within {seconds}s')


def rpc(path, method, params=None):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(1)
        conn.connect(str(path))
        version = dict(major=1, minor=1)
        conn.sendall((json.dumps(dict(protocol_version=version, type='connect', name='pair-fixture')) + '\n').encode())
        req = dict(protocol_version=version, type='request', id='pair-fixture', method=method,
                   params=params if params is not None else {})
        with conn.makefile('rb') as lines:
            hello = json.loads(lines.readline(262144))
            assert hello['type'] == 'connected', hello
            conn.sendall((json.dumps(req) + '\n').encode())
            response = json.loads(lines.readline(262144))
    assert response['type'] == 'response', response
    return response


@contextlib.contextmanager
def running(args, *, graceful=False, **kwargs):
    proc = sp.Popen(args, **kwargs)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(5)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait(5)
            if graceful:
                assert proc.returncode == 0, f'{args[0]} did not exit cleanly: {proc.returncode}'


def seed(root, names):
    project = root / 'same'
    project.mkdir(exist_ok=True)
    events = [('project.registered', dict(project_id='same', root=str(project)))]
    for name in names:
        events.append(('agent.up_requested', dict(agent_id=f'same/{name}', role=dict(name=name, harness='pi', instructions=''))))
    log = root / 'state/log'
    (log / 'events').mkdir(parents=True)
    (log / 'format').write_text('1\n')
    (log / 'events/00000001.jsonl').write_text(''.join(
        json.dumps(dict(seq=i, ts='2026-01-15T12:00:00Z', kind=kind, body=body)) + '\n'
        for i, (kind, body) in enumerate(events, 1)))


def certs(root):
    def openssl(*args):
        return sp.run(['openssl', *args], cwd=root, check=True, timeout=10, capture_output=True).stdout
    openssl('req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-noenc',
            '-subj', '/CN=U2 fixture CA', '-addext', 'basicConstraints=critical,CA:TRUE',
            '-addext', 'keyUsage=critical,keyCertSign,cRLSign', '-addext', 'subjectKeyIdentifier=hash',
            '-days', '1', '-out', 'ca.pem', '-keyout', 'ca.key')
    pins = {}
    for i, host in enumerate(('alpha', 'beta'), 1):
        openssl('req', '-new', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-noenc',
                '-subj', f'/CN={host}', '-out', f'{host}.csr', '-keyout', f'{host}.key')
        (root / 'extensions').write_text('basicConstraints=critical,CA:FALSE\n'
                                         'keyUsage=critical,digitalSignature\n'
                                         'extendedKeyUsage=serverAuth,clientAuth\n'
                                         'authorityKeyIdentifier=keyid,issuer\n'
                                         f'subjectAltName=DNS:{host}\n')
        openssl('x509', '-req', '-in', f'{host}.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key',
                '-extfile', 'extensions', '-set_serial', str(i), '-days', '1', '-out', f'{host}.pem')
        pins[host] = openssl('x509', '-in', f'{host}.pem', '-noout', '-fingerprint', '-sha256').decode().split('=')[1].strip().replace(':', '').lower()
    return pins


def environment(root):
    mapping = dict(HOME='home', ATM_SOCKET='s/atm.sock', ATM_STATE_DIR='state',
                   XDG_STATE_HOME='xdg', XDG_CONFIG_HOME='config', TMPDIR='tmp',
                   TMUX_TMPDIR='tmux', PATH='bin', ATM_PEER_CONFIG='peer.toml')
    return {key: str(root / val) for key, val in mapping.items()} | {'SHELL': '/bin/sh'}


@contextlib.contextmanager
def daemon(bin_dir, base, root, host, other, ip, remote, pins, names, net_pid, *, configured=True, prepare=None):
    env = environment(root)
    for key in ['HOME', 'XDG_STATE_HOME', 'XDG_CONFIG_HOME', 'TMPDIR', 'TMUX_TMPDIR', 'PATH']:
        Path(env[key]).mkdir(parents=True)
    path = Path(env['ATM_SOCKET'])
    path.parent.mkdir()
    Path(env['ATM_PEER_CONFIG']).write_text(f'''host = "{host}"
peer_host = "{other}"
bind = "{ip}:45670"
peer = "{remote}:45670"
certificate = "{base}/{host}.pem"
private_key = "{base}/{host}.key"
ca = "{base}/ca.pem"
peer_sha256 = "{pins[other]}"
''')
    if not configured:
        del env['ATM_PEER_CONFIG']
    seed(root, names)
    if prepare is not None:
        prepare(env)
    with start_daemon(bin_dir, root, env, net_pid) as path:
        yield path, env


@contextlib.contextmanager
def start_daemon(bin_dir, root, env, net_pid=None):
    path = Path(env['ATM_SOCKET'])
    # env -i equivalent happens after nsenter/setpriv, before atmd.
    enter = ['nsenter', f'--net=/proc/{net_pid}/ns/net', '--'] if net_pid else []
    args = [*enter, 'setpriv', '--ambient-caps=-all',
            '--inh-caps=-all', '--bounding-set=-all', 'env', '-i',
            *(f'{key}={value}' for key, value in env.items()), str(bin_dir / 'atmd'), 'start']
    with (root / 'atmd.log').open('w') as log, running(args, graceful=True, stdout=log, stderr=sp.STDOUT) as proc:
        wait_for(path.exists)
        assert proc.poll() is None
        yield path


def check_default(bin_dir, root):
    for configured in [False, True]:
        state = root / ('requested' if configured else 'plain')
        env = environment(state)
        for key in ['HOME', 'XDG_STATE_HOME', 'XDG_CONFIG_HOME', 'TMPDIR', 'TMUX_TMPDIR', 'PATH']:
            Path(env[key]).mkdir(parents=True)
        Path(env['ATM_SOCKET']).parent.mkdir()
        if not configured:
            del env['ATM_PEER_CONFIG']
        with start_daemon(bin_dir, state, env) as path:
            assert rpc(path, 'daemon.info')['result']['protocol'] == '1.1'
            assert rpc(path, 'agent.list').get('result') == []
            peer_error = rpc(path, 'peer.seats')['error']
            assert peer_error['code'] == 'unavailable' and 'peer-directory' in peer_error['message'], peer_error
            log = (state / 'atmd.log').read_text()
            assert ('ATM_PEER_CONFIG ignored' in log) == configured, log
    for name in ['atmd', 'atm']:
        dynamic = sp.run(['readelf', '-d', bin_dir / name], check=True, timeout=10, capture_output=True, text=True).stdout
        needed = [line.strip() for line in dynamic.splitlines() if '(NEEDED)' in line]
        print(f'{name}: {needed}', flush=True)
        assert not any('libssl' in line or 'libcrypto' in line for line in needed), needed
    print('default artifacts served Unix RPC with and without an explicit peer request', flush=True)


def row(host, name, online=True):
    return dict(host=host, name=f'same/{name}', online=online)


def seats(path, *, starting=False):
    response = rpc(path, 'peer.seats')
    if starting and (response.get('error') or {}).get('code') == 'unavailable':
        return None  # The TLS setup worker does not gate Unix socket readiness.
    assert response.get('error') is None, response
    return sorted(response['result'], key=lambda r: (r['host'], r['name']))


def records(root, kind):
    return [row for path in sorted((root / 'state/log/events').glob('*.jsonl'))
            for line in path.read_text().splitlines(keepends=True)
            if line.endswith('\n') and (row := json.loads(line))['kind'] == kind]


def frame(value):
    return json.dumps(value, separators=(',', ':')).encode() + b'\n'


def reject_fixture(root, ip):
    """Present unacceptable first/second frames using the configured test cert."""
    ctx = ssl.create_default_context(cafile=root / 'ca.pem')
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    ctx.load_cert_chain(root / 'beta.pem', root / 'beta.key')
    incarnation = records(root / 'B', 'journal.incarnation_set')[0]['body']['incarnation']
    local_inc = records(root / 'A', 'journal.incarnation_set')[0]['body']['incarnation']
    installed = records(root / 'A', 'peer.seats_installed')[-1]['body']
    def seats_frame(entries):
        version = entries[-1]['number'] if entries else 0
        canonical = f'atm-seats-1\n{incarnation}\n{version}\n' + ''.join(
            f'{entry["number"]} {entry["name"]}\n' for entry in entries)
        return frame(dict(type='seats', incarnation=incarnation, version=version, part=0, parts=1,
                          digest=hashlib.sha256(canonical.encode('ascii')).hexdigest(), entries=entries))
    hello = frame(dict(type='hello', version=2, host='beta', incarnation=incarnation))
    valid = seats_frame([dict(name='same/probe', number=4)])
    expected = json.loads(seats_frame(installed['entries']))
    expected_holds = {key: expected[key] for key in ['incarnation', 'version', 'digest']}
    changed_inc = ('0' if incarnation[0] != '0' else '1') + incarnation[1:]
    local_rpc = (b'{"type":"request","id":"nonpeer","method":"agent.list",'
                 b'"protocol_version":{"major":1,"minor":1},"params":{}}\n')
    fixtures = [
        ('local host in Hello', None, hello.replace(b'beta', b'alpha') + valid),
        ('wrong host in Hello', None, hello.replace(b'beta', b'gamma') + valid),
        ('wrong version', None, hello.replace(b'"version":2', b'"version":1') + valid),
        ('changed incarnation', None, hello.replace(incarnation.encode(), changed_inc.encode()) + valid),
        ('Seats before Hello', None, valid),
        ('local RPC before Hello', None, local_rpc),
        ('local RPC after Hello', hello, local_rpc),
        ('unexpected v1 frame', hello, b'{"type":"receipt","id":1,"accepted":true}\n'),
        ('invalid name among good names', hello, seats_frame([dict(name='same/probe', number=1), dict(name='same/owner', number=2)])),
        ('duplicate name', hello, seats_frame([dict(name='same/probe', number=1), dict(name='same/probe', number=2)])),
        ('over-count snapshot', hello, seats_frame([dict(name=f'same/seat-{i}', number=i + 1) for i in range(513)])),
        ('over-byte incomplete line', hello, b' ' * 65536),
        ('stalled exchange', hello, b''),
    ]
    for label, first, payload in fixtures:
        with socket.create_connection((ip, 45670), timeout=4) as tcp, ctx.wrap_socket(tcp, server_hostname='alpha') as tls:
            tls.settimeout(4)
            with tls.makefile('rb') as lines:
                if first:
                    tls.sendall(first)
                    assert json.loads(lines.readline(1024)) == dict(type='hello', version=2,
                        host='alpha', incarnation=local_inc, holds=expected_holds)
                if payload:
                    tls.sendall(payload)
                start = time.monotonic()
                # A TCP close without TLS close_notify is also a rejection.
                try:
                    result = lines.readline(65536)
                except ConnectionResetError:
                    result = b''
                assert result == b'', (label, result)
                if not payload:
                    assert time.monotonic() - start < 3, 'peer did not close by its exchange budget'
        print(f'rejected {label}', flush=True)
        time.sleep(1.1)  # one accept per retry interval


def lifecycle(bin_dir, root):
    """Observe the actual listener and local IPC while changing only private interfaces."""
    a, b = '100.88.29.1', '100.88.29.2'
    tun_a, tun_b = root / 'a.sock', root / 'b.sock'
    (root / 'link').touch()
    pins = certs(root)
    with running(['unshare', '--net', '--', 'sleep', 'infinity']) as ns:
        wait_for(lambda: os.readlink(f'/proc/{ns.pid}/ns/net') != os.environ['ATM_PAIR_DRIVER_NETNS'])
        enter = ['nsenter', f'--net=/proc/{ns.pid}/ns/net', '--']
        tun_cmd = [sys.executable, __file__, 'tun']
        def net(*args):
            return sp.run([*enter, *args], check=True, timeout=5, capture_output=True, text=True).stdout.strip()
        def listening():
            return bool(net('ss', '-Hln', 'sport', '=', ':45670'))
        with contextlib.ExitStack() as stack:
            peer = stack.enter_context(running(['unshare', '--net', '--', *tun_cmd, str(tun_b), str(tun_a), b]))
            wait_for(tun_b.exists)
            listener = stack.enter_context(contextlib.ExitStack())
            def create_listener_device():
                listener.enter_context(running([*enter, *tun_cmd, str(tun_a), str(tun_b), a]))
                wait_for(tun_a.exists)
                return json.loads(net('ip', '-j', 'link', 'show', 'tailscale0'))[0]['ifindex']
            original = create_listener_device()
            sock_a, _ = stack.enter_context(daemon(bin_dir, root, root / 'A', 'alpha', 'beta', a, b, pins, ['worker'], ns.pid))
            sock_b, _ = stack.enter_context(daemon(bin_dir, root, root / 'B', 'beta', 'alpha', b, a, pins, ['worker'], peer.pid))
            both = [row('alpha', 'worker'), row('beta', 'worker')]
            cold = [row('alpha', 'worker'), row('beta', 'worker', False)]
            def up():
                assert rpc(sock_a, 'agent.list')['result'] is not None
                return listening()
            def paired():
                return (up() and seats(sock_a, starting=True) == both
                        and seats(sock_b, starting=True) == both)
            def down():
                assert rpc(sock_a, 'agent.list')['result'] is not None
                assert rpc(sock_b, 'agent.list')['result'] is not None
                return not listening() and seats(sock_a) == cold
            wait_for(paired)
            net('ip', 'addr', 'del', f'{a}/24', 'dev', 'tailscale0')
            wait_for(down, 3)
            print('address absent: listener closed and cache offline; local agent.list remained responsive', flush=True)
            net('ip', 'addr', 'add', f'{a}/24', 'dev', 'tailscale0')
            wait_for(paired)
            print('same device/address restored: listener rebound and seats refreshed', flush=True)
            listener.close()
            tun_a.unlink()
            wait_for(down, 3)
            replacement = create_listener_device()
            assert replacement != original, (original, replacement)
            wait_for(paired)
            print(f'TUN replaced: listener rebound and seats refreshed on interface {replacement} (was {original})', flush=True)


def check(bin_dir, root):
    a, b = '100.88.29.1', '100.88.29.2'
    tun_a, tun_b = root / 'a.sock', root / 'b.sock'
    link = root / 'link'
    link.touch()
    pins = certs(root)
    tun_cmd = ['unshare', '--net', '--', sys.executable, __file__, 'tun']
    with running([*tun_cmd, str(tun_a), str(tun_b), a]) as ta, running([*tun_cmd, str(tun_b), str(tun_a), b]) as tb:
        wait_for(lambda: tun_a.exists() and tun_b.exists())
        def peer_debug(env):
            env['RUST_LOG'] = 'atmd::peer_directory=debug'
        with daemon(bin_dir, root, root / 'A', 'alpha', 'beta', a, b, pins, ['worker'], ta.pid, prepare=peer_debug) as (sock_a, env_a):
            with daemon(bin_dir, root, root / 'B', 'beta', 'alpha', b, a, pins, ['old', 'worker'], tb.pid) as (sock_b, env_b):
                both = [row('alpha', 'worker'), row('beta', 'old'), row('beta', 'worker')]
                wait_for(lambda: seats(sock_a, starting=True) == both and seats(sock_b, starting=True) == both)
                print(f'both daemons listed {both}', flush=True)
                assert rpc(sock_a, 'peer.seats', {'extra': True}).get('error'), 'parameters must be exactly {}'
                shown = sp.run([bin_dir / 'atm', 'peer', 'seats'], env=env_a, capture_output=True, text=True, timeout=5, check=True)
                assert 'alpha:same/worker' in shown.stdout and 'beta:same/worker' in shown.stdout, shown
                output = sp.run([bin_dir / 'atm', 'peer', 'seats', '--format', 'json'], env=env_a, capture_output=True, timeout=5, check=True)
                assert sorted(json.loads(output.stdout), key=lambda r: (r['host'], r['name'])) == both
                cut = time.monotonic()
                link.unlink()
                cold = [row('alpha', 'worker'), row('beta', 'old', False), row('beta', 'worker', False)]
                def offline():
                    assert rpc(sock_a, 'agent.list').get('error') is None
                    assert rpc(sock_b, 'agent.list').get('error') is None
                    return (seats(sock_a) == cold
                            and seats(sock_b) == [row('alpha', 'worker', False), row('beta', 'old'), row('beta', 'worker')])
                wait_for(offline, 7)
                print(f'TUN relay cut: both caches offline in {time.monotonic() - cut:.2f}s; local agent.list stayed responsive', flush=True)
            def peer_facts():
                return [records(root / 'A', kind) for kind in (
                    'journal.incarnation_set', 'peer.bound', 'peer.seats_installed')]
            before = peer_facts()
            log = root / 'A/atmd.log'
            offset = log.stat().st_size
            with daemon(bin_dir, root, root / 'B2', 'beta', 'alpha', b, a, pins, ['worker'], tb.pid) as (foreign, _):
                link.touch()
                # B2 can persist its incarnation before sending Hello. Require
                # A's refusal of this round before checking that nothing changed.
                def identity_refused():
                    with log.open('rb') as stream:
                        stream.seek(offset)
                        return any(b'Peer seat exchange did not complete' in line
                                   and b'journal or peer identity does not match' in line
                                   for line in stream)
                wait_for(identity_refused)
                assert records(root / 'B2', 'journal.incarnation_set')
                assert seats(sock_a) == cold and seats(foreign) == [row('beta', 'worker')]
            assert peer_facts() == before
            assert not records(root / 'B2', 'peer.bound')
            assert not records(root / 'B2', 'peer.seats_installed')
            with start_daemon(bin_dir, root / 'B', env_b, tb.pid) as restarted:
                wait_for(lambda: seats(sock_a) == both and seats(restarted, starting=True) == both)
                print('Foreign journal refused; the original persisted peer resumed without dropping a seat', flush=True)
            wait_for(lambda: seats(sock_a) == cold, 7)
            probe_args = ['nsenter', f'--net=/proc/{tb.pid}/ns/net', '--', sys.executable,
                          __file__, 'reject', str(root), a]
            with running(probe_args) as probe:
                poll = time.monotonic() + 35
                while probe.poll() is None:
                    assert time.monotonic() < poll
                    assert rpc(sock_a, 'agent.list').get('error') is None
                    assert seats(sock_a) == cold
                    time.sleep(0.15)
                assert probe.returncode == 0
            print('rejected peer input left the cached snapshot unchanged and local RPC responsive', flush=True)
            with daemon(bin_dir, root, root / 'off', 'beta', 'alpha', b, a, pins, ['worker'], tb.pid, configured=False) as (off, _):
                assert rpc(off, 'agent.list').get('error') is None
                assert rpc(off, 'peer.seats')['error']['code'] == 'unavailable'
            with daemon(bin_dir, root, root / 'bad', 'beta', 'alpha', '100.88.29.99', a, pins, ['worker'], tb.pid) as (bad, _):
                assert rpc(bad, 'agent.list').get('error') is None
                # Local seat listing cannot itself prove the link was blocked.
                wait_for(lambda: 'local tailnet interface' in (root / 'bad/atmd.log').read_text())
                print('tailnet-range address on lo refused; local agent.list worked', flush=True)


if __name__ == '__main__':
    if sys.argv[1] == 'tun':
        tun(Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4])
    elif sys.argv[1] == 'reject':
        reject_fixture(Path(sys.argv[2]), sys.argv[3])
    else:
        assert os.environ.get('ATM_PEER_TEST_SEALED') == '1', 'run inside private user/net/PID and mount namespaces only'
        with tempfile.TemporaryDirectory(prefix='pair-', dir=os.environ['TMPDIR']) as temp:
            root = Path(temp)
            try:
                os.environ['ATM_PAIR_DRIVER_NETNS'] = os.readlink('/proc/self/ns/net')
                checks = {'pair': check, 'default': check_default, 'lifecycle': lifecycle}
                mode = sys.argv[2] if len(sys.argv) > 2 else 'pair'
                if mode == 'outbound':
                    from peer_outbound import check as outbound
                    checks[mode] = outbound
                if mode == 'mail':
                    from peer_mail import check as mail
                    checks[mode] = mail
                checks[mode](Path(sys.argv[1]).resolve(), root)
            except Exception:
                for log in sorted(root.glob('*/atmd.log')):
                    print(f'--- {log}\n{log.read_text()}', file=sys.stderr)
                raise
