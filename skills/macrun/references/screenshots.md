# Temporary web-page screenshots on macOS

## Single PNG in a managed Worker

Use `scripts/webkit-shot.swift` for a single WebKit viewport capture. It uses the system WebKit with a nonpersistent website data store and runs under the existing Worker policy. The Worker needs Swift 5.9 or newer from Xcode or the Command Line Tools.

Upload the helper and any local page files into the same managed Worker workspace. From the server host, with `SKILL` set to the installed Macrun skill directory:

```bash
WORK=$(macrun scratch --worker --keep --name webkit-shot)
macrun upload "$SKILL/scripts/webkit-shot.swift" "$WORK/webkit-shot.swift"
macrun exec --workspace-root "$WORK" --timeout 60 --output out/page.png \
  'mkdir -p out && /usr/bin/swift -module-cache-path "$TMPDIR" ./webkit-shot.swift https://example.com out/page.png 1440,1000'
# Check macrun task TASK_ID for success, then collect and verify the PNG.
PNG=$(macrun download --keep "$WORK/out/page.png")
# Release the workspaces after collecting the PNG.
macrun scratch --worker --remove "$WORK"
macrun scratch --remove "$(dirname "$PNG")"
```

With MCP use `workspace_scratch`, `exec_start` with the same workspace root and command, and `task_get` to verify completion. `file_image` can read the resulting PNG. For a local HTML file inside the workspace, pass an absolute `file://` URL. The helper can read assets beside that file and in its subdirectories. Local URLs retain their query and fragment. Capture waits for two animation frames and font readiness after navigation. Hidden documents can suspend frame callbacks, so the helper provides a 32 ms timer fallback for the main frame. This is a viewport snapshot, not a measurement of real-time animation. For app-specific readiness or timing, use the CDP path below. The optional viewport size defaults to `1280,900` points. PNG pixel dimensions can scale with the display.

## Chrome on a trusted local Mac

Use `scripts/chrome-shot.sh` from the installed Macrun skill. It requires macOS and Google Chrome with unified Headless support. Set `MACRUN_CHROME_BIN` to the absolute path to a trusted Google Chrome executable when it is installed outside `/Applications/Google Chrome.app`. Run the script with `/bin/bash` so it also works with skill copies and uploads that omit executable permissions.

Each invocation creates a new Chrome profile, home and temporary directory under `MACRUN_WORKSPACE` (or the current directory for standalone use). Chrome runs with its sandbox and `--use-mock-keychain` for signed-out work. The launcher disables Crashpad for the temporary browser and reaps its jobs and removes its private directory on exit or a catchable signal. After a forced kill, check the task workspace and collect any results before releasing the workspace.

Chrome can fail to initialize its child sandbox inside a restricted Worker command, with `sandbox initialization failed: Operation not permitted` or `SIGTRAP`. Keep the Worker policy and Chrome sandbox enabled. For a Chrome capture authorized on a trusted Mac, run the helper directly on that host in its own task directory. If the Mac is also the Macrun server host, use server scratch as shown below. Otherwise, copy the task inputs and helper into a dedicated local task directory, run there, collect the outputs and release the directory.

### Single PNG

In the task directory on the chosen Mac, after putting a copy of the script there:

```bash
mkdir -p out
/bin/bash ./chrome-shot.sh screenshot https://example.com out/page.png 1440,1000
```

The optional size defaults to `1280,900`. The output parent directory must already exist inside the task workspace. For local Macrun server scratch, run these commands on the trusted macOS server host with `SKILL` set to its installed Macrun skill directory:

```bash
CAPTURE=$(macrun scratch --keep --name chrome-shot)
cp "$SKILL/scripts/chrome-shot.sh" "$CAPTURE/chrome-shot.sh"
macrun scratch --in "$CAPTURE" --run \
  'mkdir -p out && /bin/bash ./chrome-shot.sh screenshot https://example.com out/page.png 1440,1000'
# Collect and verify "$CAPTURE/out/page.png" before releasing the workspace.
macrun scratch --remove "$CAPTURE"
```

### Batch capture through CDP

Use the same task and artifact workflow. Run your existing CDP client as a foreground command under the launcher, for example:

```bash
mkdir -p out
/bin/bash ./chrome-shot.sh cdp node batch.mjs
```

Chrome selects an ephemeral loopback port. The launcher waits for the browser endpoint and passes `MACRUN_CHROME_CDP_URL` (HTTP) and `MACRUN_CHROME_CDP_WS` (browser WebSocket) to your client. Keep the client on the same Mac and use it to attach to Chrome, wait for the page state you need, and write all the PNGs under the task directory. The client exit code is returned and the browser is closed when the client finishes. Give the client a deadline for failed connections and page loads.

For example, in a project that already has Playwright installed, `batch.mjs` can connect to the supplied browser:

```js
import { chromium } from 'playwright';

const browser = await chromium.connectOverCDP(process.env.MACRUN_CHROME_CDP_URL);
try {
  const page = await browser.newPage({ viewport: { width: 1440, height: 1000 } });
  for (const [name, url] of [
    ['home', 'https://example.com/'],
    ['details', 'https://example.com/#details'],
  ]) {
    await page.goto(url);
    await page.screenshot({ path: `out/${name}.png` });
  }
} finally {
  await browser.close();
}
```

Verify the PNGs and the final task exit status. The launcher logs the Chrome PID for correlation with macOS logs when investigating a keychain error such as `-25307`.
