"""Build the examples in independent consumer projects and exercise loopback routes."""
import signal, socket, subprocess, tempfile, time
from pathlib import Path
from urllib.request import urlopen

src = Path(__file__).resolve().parent / "examples"
def get(port, path, data=None):
    with urlopen(f"http://127.0.0.1:{port}{path}", data, timeout=3) as r:
        return r.read()

with tempfile.TemporaryDirectory() as work:
    root = Path(work)
    for project, manifest, bins in [('async-demo','Cargo.toml',['hello','routes','echo']),('sync-demo','sync.toml',['sync'])]:
        app = root / project
        (app / 'src/bin').mkdir(parents=True)
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        for name in bins:
            source = (src / f'{name}.rs').read_text()
            example_port = '8081' if name == 'sync' else '8080'
            assert f'127.0.0.1:{example_port}' in source
            (app / 'src/bin' / f'{name}.rs').write_text(source.replace(example_port, str(port)))
        (app / 'Cargo.toml').write_text(f'[package]\nname="{project}"\nversion="0.1.0"\nedition="2021"\n' + (src / manifest).read_text())
        subprocess.run(["cargo","build","--quiet","--bins","--target-dir",str(root/"target")], cwd=app, check=True)
        for name in bins:
            proc = subprocess.Popen([root / "target/debug" / name])
            try:
                for i in range(80):
                    assert proc.poll() is None, name
                    try:
                        result = get(port, '/visits' if name == 'routes' else '/')
                        break
                    except ConnectionError:
                        time.sleep(.1)
                    except OSError:
                        time.sleep(.1)
                else:
                    raise RuntimeError(name)
                if name == 'hello': assert result == b'Hello, Rust!'
                if name == 'routes':
                    assert result == b'Visit 1' and get(port, '/visits') == b'Visit 2'
                    assert get(port, '/echo',b'hello') == b'hello'
                if name == 'sync': assert result == b'Hello from the loop'
                if name == 'echo':
                    assert result == b'Echo at /echo'
                    subprocess.run(['node','-e', """
                        const s = new WebSocket(process.argv[1]);
                        const timer=setTimeout(()=>process.exit(1),5000);
                        s.onopen=()=>s.send('hello');
                        s.onmessage=e=>{if(e.data!=='hello')process.exit(1);clearTimeout(timer);s.close()};
                    """, f"ws://127.0.0.1:{port}/echo"],check=True,timeout=10)
            finally:
                proc.send_signal(signal.SIGINT)
                try: code=proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
            if name != 'sync': assert code == 0
            print(name,'passed')
