"""Run after cargo build: python tests/runtime_bind_e2e.py target/debug/vtx (requires pyte)."""
import fcntl
import os
from pathlib import Path
import pty
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

import pyte


def run(binary, scratch):
    root = Path(scratch)
    config = root / '.config' / 'vtx'
    plugins = config / 'plugins'
    plugins.mkdir(parents=True)
    (config / 'config.lua').write_text('vtx.shell = "/bin/sh"\n')
    (plugins / 'test.lua').write_text('''
vtx.register_hook("on_session_create", function()
    assert(vtx.command("new-window", function(_, err)
        assert(not err, err)
        assert(vtx.command("rename-window lua-window"))
    end))
end)
''')
    env = dict(os.environ, HOME=scratch, XDG_CONFIG_HOME=str(root / '.config'), XDG_RUNTIME_DIR=scratch,
               TERM='xterm-256color', PS1='$ ')
    env.pop('VTX', None)
    server = subprocess.Popen([binary, 'server'], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    pid = None
    fd = None
    screen = pyte.Screen(100, 25)
    stream = pyte.ByteStream(screen)
    transcript = bytearray()
    count = 0

    def cli(*args):
        return subprocess.check_output([binary, *args], env=env, text=True, timeout=3).strip()

    def pump(timeout=0.15):
        end = time.monotonic() + timeout
        while (left := end - time.monotonic()) > 0 and select.select([fd], [], [], left)[0]:
            chunk = os.read(fd, 65536)
            transcript.extend(chunk)
            stream.feed(chunk)

    def keys(data):
        os.write(fd, data)
        pump()

    def check(label, pred, timeout=3):
        nonlocal count
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            pump(0.05)
            if pred():
                count += 1
                print('PASS', label, flush=True)
                return
        raise AssertionError(label + '\n' + '\n'.join(screen.display))

    def status(text):
        return text in screen.display[-1]

    try:
        deadline = time.monotonic() + 3
        while not (root / 'vtx.sock').is_socket():
            assert server.poll() is None and time.monotonic() < deadline
            time.sleep(0.02)
        pid, fd = pty.fork()
        if pid == 0:
            fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack('HHHH', 25, 100, 0, 0))
            os.execve(binary, [binary], env)
        print(f'server PID {server.pid}, attached client PID {pid}', flush=True)
        check('Lua hook submits new-window and receives callback', lambda: status('lua-window'))
        cli('bind-key', '-n', 'M-x', 'display-message', 'hi')
        pump()
        keys(b'\x1bx')
        check('runtime root binding', lambda: status('hi'))

        cli('unbind', '-a')
        pump()
        before = cli('list-windows')
        keys(b'\x01c')
        check('unbind -a removes prefix default c', lambda: cli('list-windows') == before)
        cli('bind', '-r', 'c', 'new-window', '-n', 'repeat')
        cli('set', '-g', 'repeat-time', '800')
        pump()
        keys(b'\x01c')
        keys(b'c')
        check('repeatable prefix binding', lambda: cli('list-windows').count('repeat') == 2)
        pump(0.9)
        keys(b'c\x15')
        check('repeat expires', lambda: cli('list-windows').count('repeat') == 2)

        cli('set', '-g', 'prefix', 'C-b')
        cli('bind', '[', 'copy-mode')
        cli('bind', '-T', 'copy-mode-vi', 'y', 'send-keys', '-X', 'copy-selection-and-cancel')
        pump()
        keys(b'\x02c')
        check('live prefix update', lambda: cli('list-windows').count('repeat') == 3)
        keys(b'echo COPY_RUNTIME\r')
        keys(b'\x02[')
        check('entered copy mode with new prefix', lambda: status('[COPY'))
        keys(b'k0v$y')
        check('copy-mode-vi binding executes', lambda: not status('[COPY') and b'\x1b]52;' in transcript)

        cli('bind', '-T', 'menu', 'j', 'display-message', 'custom-table')
        cli('bind', 'm', 'switch-client', '-T', 'menu')
        pump()
        keys(b'\x02m')
        keys(b'j')
        check('custom key table', lambda: status('custom-table'))
        cli('set', '-g', 'status-style', 'bg=red')
        check('status style changes rendered background', lambda: screen.buffer[24][60].bg in ('red', '800000', 'cd0000', 'ff0000'), 5)
        cli('set', '-g', 'status-position', 'top')
        check('live status moves to top', lambda: 'repeat' in screen.display[0])
        cli('set', '-g', 'status', 'off')
        check('status off hides bar', lambda: 'repeat' not in screen.display[0])
        print(f'{count} checks passed', flush=True)
    finally:
        if server.poll() is None and (root / 'vtx.sock').is_socket():
            subprocess.run([binary, 'kill-server'], env=env, capture_output=True, timeout=3)
        if pid is not None:
            if os.waitpid(pid, os.WNOHANG)[0] == 0:
                os.kill(pid, signal.SIGTERM)
                os.waitpid(pid, 0)
            os.close(fd)
        try:
            server.wait(timeout=2)
        except subprocess.TimeoutExpired:
            server.kill()
            server.wait()


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='vtx-runtime-e2e-') as scratch:
        run(str(Path(sys.argv[1]).resolve()), scratch)
