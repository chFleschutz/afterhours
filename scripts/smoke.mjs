// Runs the whole app on invented projects (`examples/demo.rs`) and uses it as the owner does:
// the real window, page, host and tray, without GitHub or `claude`. It drives the page over the
// webview's debug port.
//
//   cargo build --example demo && node scripts/smoke.mjs target/debug/examples/demo.exe [folder]
//
// The app starts in the tray. Its window shows for a moment at each second launch, because that
// is what a second launch is for. Needs Node 22 or newer.

import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const PORT = 47488;
const [demo, folder] = process.argv.slice(2);
if (!demo) throw new Error('usage: node scripts/smoke.mjs <demo.exe> [data folder]');
// It is started from other folders, too.
const exe = path.resolve(demo);
const data = path.resolve(folder ?? path.join(os.tmpdir(), `afterhours-smoke-${process.pid}`));
fs.rmSync(data, { recursive: true, force: true });
fs.mkdirSync(data, { recursive: true });
const env = {
  ...process.env,
  AFTERHOURS_HOME: data,
  WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT}`,
};

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
/** What `find` gives as soon as it gives something, else `undefined` after `ms`. */
async function until(find, ms, goOn = () => true) {
  for (const end = Date.now() + ms; Date.now() < end && goOn(); await sleep(20)) {
    const found = await Promise.resolve().then(find).catch(() => undefined);
    if (found) return found;
  }
}

let failures = 0;
/** The process of the app that was started last. */
let newest;

// Nothing below may wait without end: that would hold up a CI job for hours.
setTimeout(() => {
  console.log('FAIL it takes more than five minutes');
  newest?.kill();
  process.exit(1);
}, 5 * 60_000).unref();

function check(what, ok, found) {
  if (!ok) failures += 1;
  console.log(ok ? 'ok  ' : 'FAIL', what, ok ? '' : `\n     found: ${JSON.stringify(found)}`);
}

/** The page of the app that runs, by the webview's debug port. */
async function anyPage() {
  const pages = await fetch(`http://127.0.0.1:${PORT}/json`).then((answer) => answer.json());
  return pages.find((page) => page.type === 'page');
}

/** The app, started and with its page drawn. */
class App {
  static async start(args, meanwhile = () => {}) {
    const app = new App();
    app.began = Date.now();
    // A release build started by a shell gives it back its prompt and goes on in a copy of
    // itself. This says that it is the copy, so that it can be watched.
    app.process = newest = spawn(exe, ['--from-shell', ...args], { env, stdio: 'ignore' });
    app.process.on('exit', (code) => (app.code = code));
    meanwhile(app);
    const page = await app.until(anyPage, 30_000);
    if (!page) throw new Error(`no page; the app ended with ${app.code}`);
    app.socket = new WebSocket(page.webSocketDebuggerUrl);
    await new Promise((open) => (app.socket.onopen = open));
    app.waiting = new Map();
    app.console = [];
    app.sent = 0;
    app.socket.onmessage = ({ data }) => {
      const message = JSON.parse(data);
      if (message.id) app.waiting.get(message.id)(message);
      else if (/consoleAPICalled|exceptionThrown|entryAdded/.test(message.method)) app.console.push(JSON.stringify(message.params).slice(0, 300));
    };
    await app.tell('Log.enable');
    await app.tell('Runtime.enable');
    app.drawn = (await app.until(() => app.page(ROWS), 20_000)) && Date.now() - app.began;
    return app;
  }

  /** As the function above, but not longer than the app runs. */
  until(find, ms = 5_000) {
    return until(find, ms, () => this.code === undefined);
  }

  tell(method, params = {}) {
    return new Promise((done) => {
      this.waiting.set((this.sent += 1), done);
      this.socket.send(JSON.stringify({ id: this.sent, method, params }));
    });
  }

  async page(expression) {
    const { result } = await this.tell('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (result?.exceptionDetails) throw new Error(result.exceptionDetails.exception?.description);
    return result?.result?.value;
  }

  text(selector = 'body') {
    return this.page(`document.querySelector(${JSON.stringify(selector)})?.innerText ?? ''`);
  }

  /** Whether `selector` shows `text` within a few seconds. */
  async shows(what, selector, text, ms) {
    const found = await this.until(async () => (await this.text(selector)).includes(text), ms);
    check(what, found, found ? undefined : (await this.text(selector)).slice(0, 600));
  }

  async click(text, selector = 'button') {
    const button = `[...document.querySelectorAll(${JSON.stringify(selector)})].find((button) => !button.disabled && button.innerText.includes(${JSON.stringify(text)}))`;
    const clicked = await this.until(() => this.page(`(${button}?.click(), !!${button})`));
    if (!clicked) check(`there is a button ${text}`, false, (await this.text()).slice(0, 600));
  }

  /** Calls a command as the page does, and gives its answer or its error. */
  call(command, args = {}) {
    return this.page(
      `window.__TAURI_INTERNALS__.invoke(${JSON.stringify(command)}, ${JSON.stringify(args)}).then((answer) => ({ answer }), (error) => ({ error }))`,
    );
  }

  async quit() {
    this.call('quit');
    await this.until(() => false, 10_000);
    check('it quits by itself', this.code === 0, this.code);
    if (this.code === undefined) this.process.kill();
    await sleep(300);
  }
}

const ROWS = `[...document.querySelectorAll('[data-row]')].length`;

/** Of the app and the webview's processes, in MB. */
function memory(pid) {
  const list = spawnSync(
    'powershell',
    ['-NoProfile', '-Command', 'Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, PrivatePageCount, WorkingSetSize | ConvertTo-Json -Compress'],
    { encoding: 'utf8', maxBuffer: 1 << 26 },
  );
  const all = JSON.parse(list.stdout);
  const tree = all.filter((one) => one.ProcessId === pid);
  for (const one of tree) tree.push(...all.filter((child) => child.ParentProcessId === one.ProcessId && !tree.includes(child)));
  const sum = (key) => Math.round(tree.reduce((sum, one) => sum + one[key], 0) / 2 ** 20);
  return `${tree.length} processes, ${sum('PrivatePageCount')} MB private, ${sum('WorkingSetSize')} MB working set`;
}

/** Whether the app of this process shows its window. The page cannot tell. */
function visible(pid) {
  const script = `Add-Type -Name User -Namespace Win -MemberDefinition '
    public delegate bool Each(IntPtr window, IntPtr none);
    [DllImport("user32.dll")] public static extern bool EnumWindows(Each each, IntPtr none);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr window, System.Text.StringBuilder text, int most);'
    [void][Win.User]::EnumWindows({ param($window)
      $process = 0; [void][Win.User]::GetWindowThreadProcessId($window, [ref]$process)
      $text = New-Object Text.StringBuilder 100; [void][Win.User]::GetWindowText($window, $text, 100)
      if ($process -eq ${pid} -and "$text" -eq 'afterhours' -and [Win.User]::IsWindowVisible($window)) { $script:shown = 'visible' }
      $true }, 0)
    $script:shown`;
  return spawnSync('powershell', ['-NoProfile', '-Command', script], { encoding: 'utf8' }).stdout.includes('visible');
}

const saved = () => JSON.parse(fs.readFileSync(path.join(data, 'app.json'), 'utf8'));
const log = () => fs.readFileSync(path.join(data, 'afterhours.log'), 'utf8');

let app = await App.start(['--tray']);
try {
  console.log(`     first drawn page of a new data folder after ${app.drawn} ms`);
  await app.shows('the page draws the projects of last time', 'aside', 'Characters move like a player');
  await app.shows('and those of the other one', 'aside', 'website');
  check('the choice for notifications is taken', (await app.call('set_notifications', { on: false })).error === undefined);

  await app.click('Give the thesis a page', '[data-row]');
  await app.click('Merge into main', 'main button');
  await app.shows('an act is asked back', '[role=alert]', 'runs no checks');
  await app.click('', '[role=alert] button');
  const merged = await app.until(async () => !(await app.text('aside')).includes('Give the thesis'));
  check('the owner says it again and the act is done', merged, await app.text('aside'));
  check('the driver had both', log().match(/act Merge/g)?.length === 2, log().match(/act .*/g));

  await app.click('Characters move like a player', '[data-row]');
  await app.click('Run', 'main button');
  await app.click('Move a capsule along walls', '[data-row]');
  await app.shows('a session is read while it writes', 'main', 'I read the issue', 8_000);
  await app.shows('and goes on', 'main', 'The rule belongs', 10_000);

  const plain = path.join(data, 'plain');
  fs.mkdirSync(plain);
  const refused = await app.call('open_folder', { path: plain });
  check('a folder that is no project is refused with a sentence', refused.error?.text.includes('not in a git repository'), refused);
  const unknown = await app.call('act', { project: 'demo/none', act: { act: 'refresh' } });
  check('an act on a closed project answers', unknown.error?.kind === 'closed', unknown);
  const link = await app.call('open_link', { url: 'file:///C:/Windows/System32/calc.exe' });
  check('only links to GitHub and Claude open', link.error?.kind === 'rejected', link);

  await app.tell('Page.reload');
  await app.until(async () => (await app.page(ROWS)) === 0, 500);
  await app.shows('a page that is loaded again draws all', 'aside', 'Characters move like a player');
  // What was on its way when the page went may still come.
  await sleep(500);
  app.console = [];
  await app.call('set_at_once', { n: 3 });
  await app.shows('a change arrives', 'aside', '3 at once');
  await sleep(2_500);
  // Tauri complains in the page when a message comes for the page before.
  check('and no old feed goes on', app.console.length === 0, app.console);
  console.log(`     in the tray, with sessions: ${memory(app.process.pid)}`);

  await app.call('act', { project: 'demo/aegis-engine', act: { act: 'stop_now' } });
  const paused = await app.until(() => saved().projects[0].activity === 'paused');
  check('stop now leaves the project paused', paused, saved());

  const manual = path.join(data, 'checkouts', 'manual');
  fs.mkdirSync(manual);
  const second = spawnSync(exe, [manual], { env, timeout: 15_000 });
  check('a second launch ends at once', second.status === 0, second.status);
  await app.shows('and the first opens its folder', 'aside', 'manual');
  await app.shows('and shows it', 'main', 'manual');
  await app.quit();
  check('all drivers were closed', log().match(/driver closed/g)?.length === 4, log().match(/driver closed.*/g));
  check('and the projects are saved', saved().projects.length === 3, saved());

  fs.writeFileSync(path.join(data, 'gh-signed-out'), '');
  app = await App.start(['--tray']);
  console.log(`     first drawn page after ${app.drawn} ms`);
  await app.shows('the next start has all three', 'aside', 'manual');
  const problems = await app.until(async () => (await app.text('aside')).match(/GitHub is signed out/g)?.length);
  check('signed out of GitHub is one thing to do', problems === 1, await app.text('aside'));
  await app.click('GitHub is signed out', '[data-row]');
  await app.click('Sign in', 'main button');
  await app.shows('after the sign-in the projects start by themselves', 'aside', 'Characters move', 25_000);
  console.log(`     in the tray, at rest: ${memory(app.process.pid)}`);
  check('without an error in the page', app.console.length === 0, app.console);
  check('in the tray there is no window', !visible(app.process.pid));

  // The owner quits, and starts it again while the sessions still end.
  fs.writeFileSync(path.join(data, 'slow-end'), '');
  const ending = app;
  ending.call('quit');
  await sleep(700);
  check('the sessions take their time to end', ending.code === undefined, ending.code);
  const again = spawn(exe, ['--from-shell', '--tray'], { env, stdio: 'ignore' });
  await ending.until(() => false, 10_000);
  // Any wait here goes by what happened, not by the clock: a busy PC takes its time.
  const page = await until(anyPage, 30_000);
  check('who starts it while it quits gets a new one', ending.code === 0 && again.exitCode === null && page, [ending.code, again.exitCode, page]);
  fs.rmSync(path.join(data, 'slow-end'));
  again.kill();
  // Its webview ends a moment after it. The next one could not have the port before.
  await until(() => anyPage().then(() => false, () => true), 10_000);

  // After that kill, and with a second launch while the first has no window yet. By the log, not
  // by the clock: on a busy PC the second one could otherwise come first.
  const starts = () => log().match(/with the data in/g)?.length ?? 0;
  const before = starts();
  app = await App.start(['--tray'], async (app) => {
    if (await app.until(() => starts() > before)) spawn(exe, ['--from-shell'], { env, stdio: 'ignore', cwd: data });
  });
  await app.shows('it comes up again after a kill', 'aside', 'manual');
  const shown = await app.until(() => visible(app.process.pid), 5_000);
  check('and a launch while it starts has its window shown', shown);
  await app.quit();
} catch (error) {
  check('the test gets to its end', false, String(error));
} finally {
  if (app.code === undefined) app.process.kill();
}
if (failures === 0 && !folder) {
  // The webview's processes hold it for a moment longer.
  const gone = await until(() => (fs.rmSync(data, { recursive: true, force: true }), true), 20_000);
  if (!gone) console.log(`the data stays in ${data}`);
}
console.log(failures === 0 ? 'all well' : `${failures} failed; the data is in ${data}`);
process.exit(failures === 0 ? 0 : 1);
