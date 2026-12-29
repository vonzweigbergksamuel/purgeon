"""What the test files share: fixture folders, a sandboxed way to run the program, the program
in a pseudo terminal, and the runner.

The program deletes folders. So everything a test does happens in a fresh temporary folder of
its own, with HOME, the cache and TMPDIR inside it."""
import io, json, os, pty, re, shutil, signal, subprocess, sys, tempfile, termios, threading, time, unittest
from concurrent.futures import ThreadPoolExecutor

if len(sys.argv) < 2 or sys.argv[1].startswith("-"):
    sys.exit(sys.modules["__main__"].__doc__)
PROGRAM = os.path.abspath(sys.argv[1])
if not (os.path.isfile(PROGRAM) and os.access(PROGRAM, os.X_OK)):
    sys.exit(f"not a program: {PROGRAM}")

MACOS = sys.platform == "darwin"
LINUX = sys.platform.startswith("linux")
WAIT = 60  # seconds, for what a busy machine may take
MARKER = ".vampkill-fixture"

# A shell starts background jobs with Ctrl-C ignored, a child inherits that, and the program
# respects it. A handler (unlike "ignore") is not inherited, so tests can interrupt.
for _sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM):
    if signal.getsignal(_sig) == signal.SIG_IGN:
        signal.signal(_sig, lambda *_: None)


# ───────────── looking at files ─────────────

def du(path):
    """Allocated bytes of the files below `path`, and the number of folders below it."""
    size = folders = 0
    for e in os.scandir(path):
        if e.is_dir(follow_symlinks=False):
            s, f = du(e.path)
            size, folders = size + s, folders + f + 1
        else:
            size += e.stat(follow_symlinks=False).st_blocks * 512
    return size, folders


def du_files(path):
    return du(path)[0]


def listing(root):
    return sorted(
        os.path.relpath(os.path.join(d, n), root) for d, ds, fs in os.walk(root) for n in ds + fs
    )


exists = os.path.lexists  # a dangling symlink exists too


def read(path):
    with open(path, "rb") as f:
        return f.read()


def write(path, data):
    with open(path, "wb") as f:
        f.write(data if isinstance(data, bytes) else os.fsencode(data))


def trash_entries(trash):
    """What is in a trash folder besides its marker file (nothing if there is no such folder)."""
    try:
        return [n for n in os.listdir(trash) if n != ".vampkill-trash"]
    except OSError:
        return []


def wait_until(condition, timeout=WAIT):
    end = time.monotonic() + timeout
    while not condition():
        if time.monotonic() > end:
            return False
        time.sleep(0.005)
    return True


def wait_gone(path, timeout=WAIT):
    return wait_until(lambda: not exists(path), timeout)


def wait_trash_empty(trash, timeout=WAIT):
    return wait_until(lambda: not trash_entries(trash), timeout)


# ───────────── JSON ─────────────

class Object(dict):
    def __missing__(self, key):
        raise AssertionError(f"missing key {key!r} in {dict(self)}")


def parse(text):
    """Strict: UTF-8, no key twice, no NaN."""
    def pairs(items):
        doc = Object(items)
        if len(doc) != len(items):
            raise ValueError(f"a key is there twice: {[k for k, _ in items]}")
        return doc

    def constant(name):
        raise ValueError(f"{name} is not JSON")

    return json.loads(text.decode("utf-8"), object_pairs_hook=pairs, parse_constant=constant)


def paths(results):
    return sorted(r["path"] for r in results)


# ───────────── fixtures ─────────────

class Fixture:
    """A folder of its own for a test: `work` (projects, and the current folder of the program),
    `home`, `cache` and `tmp`. Made by `Case.fx`, which also removes it."""

    def __init__(self, name, parent=None):
        self.root = os.path.realpath(tempfile.mkdtemp(prefix=f"vampkill-tests-{name}-", dir=parent))
        write(os.path.join(self.root, MARKER), "safe to delete")
        self.work, self.home, self.cache, self.tmp = (
            os.path.join(self.root, d) for d in ("work", "home", "cache", "tmp")
        )
        for d in (self.work, self.home, self.tmp):  # the program makes `cache` itself
            os.mkdir(d)
        self.trash = os.path.join(self.cache, "vampkill", ".vampkill-trash")
        self.trashes = os.path.join(self.cache, "vampkill", "trashes")
        self.children, self.terms = [], []
        # Without git's variables: GIT_DIR, which is set in a git hook, points at a real repository.
        self.env = {k: v for k, v in os.environ.items()
                    if k not in ("NO_COLOR", "XDG_CONFIG_HOME") and not k.startswith("GIT_")}
        self.env.update(HOME=self.home, XDG_CACHE_HOME=self.cache, TMPDIR=self.tmp)

    def remove(self):
        for child in self.children:
            if child.poll() is None:  # only after a failed test
                child.kill()
                child.wait()
        for term in self.terms:
            term.close()
        # Let a background process that the test started finish first.
        wait_trash_empty(self.trash, 10)
        if not os.path.isfile(os.path.join(self.root, MARKER)):
            raise AssertionError(f"no marker file, so not removed: {self.root}")
        subprocess.run(["chmod", "-R", "u+rwx", self.root], capture_output=True)
        for attempt in range(20):
            try:
                return shutil.rmtree(self.root)
            except FileNotFoundError:
                if not exists(self.root):
                    return
            except OSError:  # the background process is just writing its last file
                if attempt == 19:
                    raise
            time.sleep(0.1)

    def p(self, rel):
        """A path in `work`. One that leaves the fixture is a mistake in the test."""
        path = os.path.normpath(os.path.join(self.work, rel))
        if not path.startswith(self.root + os.sep):
            raise AssertionError(f"outside the fixture: {rel!r}")
        return path

    def dir(self, *rels):
        for rel in rels:
            os.makedirs(self.p(rel), exist_ok=True)
        return self.p(rels[-1])

    def file(self, rel, size=2):
        path = self.p(rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        write(path, b"x" * size)
        return path

    def project(self, rel, packages=1, files=1):
        """A small npm project. Returns its node_modules."""
        self.file(f"{rel}/package.json", 20)
        for k in range(packages):
            for f in range(files):
                self.file(f"{rel}/node_modules/pkg{k}/lib/f{f}.js", 1000 + f * 37)
        self.file(f"{rel}/node_modules/.package-lock.json", 50)
        return self.p(f"{rel}/node_modules")

    def age(self):
        """Make it look as if nobody has touched anything here for years."""
        subprocess.run(["find", self.work, "-exec", "touch", "-h", "-t", "202001010000", "{}", "+"], check=True)

    def git(self, folder, *args):
        """Run git without the settings of whoever runs the tests."""
        out = self.command(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-C", self.p(folder), *args],
            env={"GIT_CONFIG_NOSYSTEM": "1"},
        )
        if out.returncode != 0:
            raise AssertionError(f"git {args}: {out.stderr}")

    def command(self, args, cwd=None, env={}):
        """Run any program, sandboxed. A run that hangs is an error."""
        return subprocess.run(args, cwd=cwd or self.work, env={**self.env, **env}, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=2 * WAIT)

    def run(self, *args, cwd=None, env={}):
        return self.command([PROGRAM, *args], cwd, env)

    def json(self, *args, cwd=None, env={}):
        """Run with --json. Returns the document and the exit code."""
        out = self.run(*args, "--json", cwd=cwd, env=env)
        try:
            return parse(out.stdout), out.returncode
        except ValueError as e:
            raise AssertionError(f"invalid JSON ({e}):\n{out.stdout}\nstderr: {out.stderr}")

    def start(self, *args, env={}, **streams):
        """Start the program and return at once. Its output is thrown away unless `streams` says otherwise."""
        streams = {"stdin": subprocess.DEVNULL, "stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL, **streams}
        child = subprocess.Popen([PROGRAM, *args], cwd=self.work, env={**self.env, **env}, **streams)
        self.children.append(child)
        return child


class Term:
    """The program in a pseudo terminal."""

    # up to its letter; one that is not complete yet is left out as well
    ESCAPE = re.compile(r"\x1b\[(?:(?!\x1b\[)[^A-Za-z])*[A-Za-z]?")

    def __init__(self, fx, *args):
        self.keys, tty = pty.openpty()
        try:
            self.child = fx.start(*args, stdin=tty, stdout=tty, stderr=tty)
        except BaseException:
            os.close(tty)
            raise
        self.screen = bytearray()
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()
        threading.Thread(target=self.end, args=(tty,), daemon=True).start()
        fx.terms.append(self)

    def end(self, tty):
        """Close the program's side when everything it wrote is read: macOS throws away what is
        left a second after the last one closes it, which a slow machine needs longer for."""
        self.child.wait()
        try:
            termios.tcdrain(tty)
        except (OSError, termios.error):  # the terminal is closed already
            pass
        os.close(tty)

    def read(self):
        try:
            while data := os.read(self.keys, 4096):
                self.screen += data
        except OSError:  # how Linux says that the program has ended
            pass

    def close(self):
        """After the program has ended: then the reader ends too."""
        self.reader.join(5)
        if not self.reader.is_alive():
            os.close(self.keys)

    def press(self, keys):
        os.write(self.keys, keys.encode())

    def drawn(self):
        """Everything drawn so far, without the styling."""
        return self.ESCAPE.sub("", bytes(self.screen).decode("utf-8", "replace"))

    def shows(self, text):
        return text in self.drawn()

    def wait_for(self, text, timeout=WAIT):
        # Nothing more comes once the program has ended: then there is no need to wait.
        wait_until(lambda: self.shows(text) or not self.reader.is_alive(), timeout)
        if not self.shows(text):
            raise AssertionError(f"no {text!r} on screen:\n{self.drawn()!r}")

    def wait(self):
        return self.child.wait(WAIT)


class Disk:
    """A small disk image, mounted in the fixture (macOS). Made by `Case.disk`."""

    def __init__(self, fx, rel, kind):
        self.at = fx.dir(rel)
        self.image = os.path.join(fx.root, rel.replace("/", "-") + ".dmg")
        self.hdiutil("create", "-size", "20m", "-fs", kind, "-volname", "VAMPKILL", self.image)
        self.attach()

    def hdiutil(self, *args):
        out = subprocess.run(["hdiutil", *args], capture_output=True, text=True, timeout=2 * WAIT)
        if out.returncode != 0:
            raise AssertionError(f"hdiutil {args}: {out.stderr}")
        return out.stdout

    def attach(self):
        # the first line is the whole disk
        self.device = self.hdiutil("attach", self.image, "-nobrowse", "-mountpoint", self.at).split()[0]

    def detach(self):
        """macOS may look at a new disk itself, and then it is busy for a moment: try again."""
        why = []

        def ejected():
            try:
                self.hdiutil("detach", "-force", self.device)
                return True
            except AssertionError as e:
                why.append(e)
                time.sleep(0.2)

        if self.device:
            if not wait_until(ejected):
                raise why[-1]
            self.device = None


class Case(unittest.TestCase):
    maxDiff = None

    def fx(self, name, parent=None):
        fixture = Fixture(name, parent)
        self.addCleanup(fixture.remove)
        return fixture

    def disk(self, fx, rel, kind):
        disk = Disk(fx, rel, kind)
        self.addCleanup(disk.detach)
        return disk

    def number(self, value, want, msg=None):
        """assertEqual, but false is not 0 and 1.0 is not 1."""
        self.assertIs(type(value), int, msg)
        self.assertEqual(value, want, msg)

    def in_time(self, attempt):
        """For tests that interrupt a delete: on a busy machine it may be done before the signal
        arrives. `attempt` returns False then, and is tried again."""
        self.assertTrue(any(attempt() for _ in range(10)), "the delete always finished first")


# ───────────── the runner ─────────────

def run(test):
    out = io.StringIO()
    start = time.monotonic()
    result = unittest.TextTestRunner(out, verbosity=0).run(test)
    if result.skipped:
        state = f"skipped: {result.skipped[0][1]}"
    elif result.expectedFailures:
        state = "expected failure"
    else:
        state = "ok" if result.wasSuccessful() else "FAILED"
    line = f"{name(test)}: {state} ({time.monotonic() - start:.1f} s)"
    return result.wasSuccessful(), line, out.getvalue()


def name(test):
    return test.id().split(".")[-1]


def main(case):
    """Run the tests of `case`, or only those named after the program, and exit."""
    tests = {name(t): t for t in unittest.defaultTestLoader.loadTestsFromTestCase(case)}
    wanted = [n if n.startswith("test_") else f"test_{n}" for n in sys.argv[2:]] or list(tests)
    if unknown := [n for n in wanted if n not in tests]:
        sys.exit(f"no such test: {', '.join(unknown)}")
    failed = 0
    # Most of the time goes to waiting for programs, so the tests run side by side.
    with ThreadPoolExecutor(4) as pool:
        for ok, line, details in pool.map(run, [tests[n] for n in wanted]):
            print(line if ok else f"{line}\n{details}", flush=True)
            failed += not ok
    if failed:
        print(f"{failed} of {len(wanted)} tests failed")
    sys.exit(failed > 0)
