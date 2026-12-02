"""Run after cargo build: python tests/copy_extras_e2e.py target/debug/vtx (requires pyte).

escape-time, renumber-windows, copy-mode counts, search highlighting,
mouse drag-select and the emacs copy-mode table."""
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
        check('attached', lambda: status('0:'))

        def row_of(text):
            return next(i for i, line in enumerate(screen.display) if line.startswith(text))

        def buffer():
            return cli('show-buffer')

        # escape-time: Escape then x within the window is M-x.
        cli('set', '-s', 'escape-time', '400')
        cli('bind', '-n', 'M-x', 'display-message', 'joined-meta')
        pump()
        os.write(fd, b'\x1b')
        time.sleep(0.1)
        keys(b'x')
        check('escape-time joins Escape + key', lambda: status('joined-meta'))
        cli('set', '-s', 'escape-time', '0')
        cli('bind', '-n', 'M-x', 'display-message', 'joined-again')
        pump(0.3)
        os.write(fd, b'\x1b')
        time.sleep(0.1)
        keys(b'x\x15')
        pump(0.5)
        assert not status('joined-again'), 'escape-time 0 must not join'
        count += 1
        print('PASS escape-time 0 keeps Escape separate', flush=True)

        # renumber-windows off leaves the gap after kill-window.
        cli('set', '-g', 'renumber-windows', 'off')
        cli('new-window', '-d')
        cli('new-window', '-d')
        cli('kill-window', '-t', '1')
        check('renumber-windows off keeps numbers',
              lambda: [l.split(':')[0] for l in cli('list-windows').splitlines()] == ['0', '2'] and status('2:'))
        cli('set', '-g', 'renumber-windows', 'on')
        check('renumber-windows on closes the gap',
              lambda: [l.split(':')[0] for l in cli('list-windows').splitlines()] == ['0', '1'])

        keys(b"clear; printf 'L%s\\n' 1 2 3 4 5 6 7 8 9\r")
        check('lines printed', lambda: any(l.startswith('L9') for l in screen.display))

        # Count prefix: 5k from the prompt line lands on L5.
        keys(b'\x01[')
        check('copy mode', lambda: status('[COPY'))
        keys(b'5')
        check('count shown in indicator', lambda: status('repeat: 5'))
        keys(b'k0v$y')
        check('5k moves five lines', lambda: not status('[COPY') and buffer() == 'L5')

        # Search highlighting.
        keys(b'\x01[')
        keys(b'?')
        check('search prompt', lambda: status('(search up)'))
        keys(b'L\r')
        def highlighted(text):
            r = row_of(text)
            # Only the match ("L") is coloured, not the rest of the line.
            return screen.buffer[r][0].bg != 'default' and screen.buffer[r][1].bg == 'default'
        check('search matches highlighted', lambda: highlighted('L3') and highlighted('L8'))
        keys(b'q')
        check('left copy mode', lambda: not status('[COPY'))

        # Mouse drag in copy mode selects and copies.
        keys(b'\x01[')
        check('copy mode for mouse', lambda: status('[COPY'))
        r = row_of('L3') + 1
        keys(f'\x1b[<0;1;{r}M'.encode())
        keys(f'\x1b[<32;1;{r}M'.encode())
        keys(f'\x1b[<32;2;{r}M'.encode())
        keys(f'\x1b[<0;2;{r}m'.encode())
        check('mouse drag copies the selection', lambda: not status('[COPY') and buffer() == 'L3')

        # emacs copy-mode keys.
        cli('setw', '-g', 'mode-keys', 'emacs')
        pump()
        keys(b'\x01[')
        check('copy mode (emacs)', lambda: status('[COPY'))
        # C-a is the prefix here, so Home stands in for start-of-line.
        keys(b'\x10\x10\x1b[H\x00\x05')
        keys(b'\x1bw')
        check('emacs C-p Home C-Space C-e M-w copies', lambda: not status('[COPY') and buffer() == 'L8', 5)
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
