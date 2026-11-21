#!/usr/bin/env python3
"""Exercise bare launch and selection of an existing session without replay in a PTY."""
import fcntl
import http.server
import json
import os
import pathlib
import pty
import select
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from system_smoke import Model
from terminal_screen import TextScreen

# LayerAgent refuses private directories below symlinks; macOS reaches its
# temporary directory through one (/var -> /private/var).
# macOS temporary directories are long enough to push runtime sockets past the
# 104-byte UNIX socket path limit; use the short real /tmp there instead.
tempfile.tempdir = os.path.realpath('/tmp' if sys.platform == 'darwin' else tempfile.gettempdir())


def main():
    binary = str(pathlib.Path('target/debug/layeragent').resolve())
    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory(prefix='layeragent-tui-') as temporary:
        base = pathlib.Path(temporary)
        home, workspace = base / 'state', base / 'workspace'
        workspace.mkdir()
        command = [binary, '--home', str(home)]
        subprocess.run(command + ['init', '--protocol', 'openai_chat', '--model', 'wrong-model-if-selection-is-ignored', '--base-url', f'http://127.0.0.1:{server.server_port}/v1'], check=True, capture_output=True)
        with (home / 'config.toml').open('a') as config:
            config.write('\n[models.secondary]\nprovider = "primary"\nid = "smoke-fixture"\ncontext_window = 32768\ntools = true\n')
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 100, 0, 0))
        process = subprocess.Popen(command, cwd=str(workspace), stdin=slave, stdout=slave, stderr=slave, env=dict(os.environ, TERM='xterm-256color'), start_new_session=True)
        os.close(slave)
        captured = bytearray()
        screen = TextScreen(100, 24)

        def until(predicate, seconds=20):
            deadline = time.monotonic() + seconds
            while time.monotonic() < deadline:
                if select.select([master], [], [], .05)[0]:
                    try:
                        chunk = os.read(master, 65536)
                        captured.extend(chunk)
                        screen.feed(chunk)
                    except OSError:
                        pass
                if predicate():
                    return
                # Re-check after observing an exit: the process may have exited
                # between the predicate and the poll, which is not early.
                if process.poll() is not None and not predicate():
                    raise AssertionError(f'TUI exited early: {captured[-2000:]!r}')
            raise AssertionError(f'TUI timeout: {screen.text()}')

        try:
            until(lambda: b'LayerAgent' in captured and 'Escribe tu mensaje'.encode() in captured)
            os.write(master, b'/model\r')
            until(lambda: 'Buscar modelo' in screen.text())
            os.write(master, b'secondary\r')
            until(lambda: 'secondary · workspace' in screen.text() and 'Buscar modelo' not in screen.text())
            os.write(master, b'Verify the terminal flow\r')
            database = home / 'data/default/tenants/default/state.db'

            def completed():
                with sqlite3.connect(database) as connection:
                    committed = connection.execute("SELECT count(*) FROM turns WHERE state='completed'").fetchone()[0] == 1
                # The database commits before the client receives the final event.
                # Ctrl+C while the UI is still busy means cancel, not quit. Wait
                # for the actual idle status rendered after the assistant text.
                answer = captured.find(b'verified')
                idle = answer >= 0 and b'Listo' in captured[answer:]
                return committed and idle

            until(completed)
            with sqlite3.connect(database) as connection:
                assert connection.execute('SELECT selected_model FROM sessions').fetchone()[0] == 'secondary'
            os.write(master, b'/effort high\r')
            until(lambda: b'Esfuerzo de sesi' in captured)
            os.write(master, b'/context\r')
            until(lambda: b'Contexto estimado' in captured)
            os.write(master, b'/compact\r')
            until(lambda: b'Checkpoint' in captured and b'mechanical' in captured)
            with sqlite3.connect(database) as connection:
                assert connection.execute('SELECT effort FROM sessions').fetchone()[0] == 'high'
                assert connection.execute('SELECT count(*) FROM context_checkpoints').fetchone()[0] == 1
                assert connection.execute('SELECT count(*) FROM messages').fetchone()[0] >= 2
                assert connection.execute('SELECT count(*) FROM turns').fetchone()[0] == 1
            os.write(master, b'\x03')
            # Keep consuming the farewell animation. A PTY has a small output
            # buffer; waiting without reading can block the terminal writer and
            # falsely report a shutdown timeout.
            until(lambda: process.poll() is not None, seconds=5)
            process.wait(timeout=1)
            assert process.returncode == 0
            if select.select([master], [], [], .2)[0]:
                try:
                    captured.extend(os.read(master, 65536))
                except OSError:
                    pass
            assert b'\x1b[?1049l' in captured, 'alternate screen was not restored'
            os.close(master)
            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 24, 100, 0, 0))
            captured.clear()
            screen = TextScreen(100, 24)
            process = subprocess.Popen(command, cwd=str(workspace), stdin=slave, stdout=slave, stderr=slave, env=dict(os.environ, TERM='xterm-256color'), start_new_session=True)
            os.close(slave)
            until(lambda: b'Sesiones de' in captured)
            os.write(master, b'1\n')
            until(lambda: 'Escribe tu mensaje'.encode() in captured and b'secondary' in captured)
            os.write(master, b'\x03')
            until(lambda: process.poll() is not None)
            assert process.returncode == 0
            with sqlite3.connect(database) as connection:
                assert connection.execute('SELECT count(*) FROM sessions').fetchone()[0] == 1
                assert connection.execute('SELECT count(*) FROM turns').fetchone()[0] == 1
            print(json.dumps({'bare_launch_and_existing_session_selection': 'passed'}))
        finally:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)
            os.close(master)
            subprocess.run(command + ['stop'], capture_output=True, timeout=10)
    server.shutdown()


if __name__ == '__main__':
    main()
