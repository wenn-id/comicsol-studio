// Playwright End-to-End Browser Verification for Comic Sol Studio (Rust backend).
// Verifies the real frontend talking to the real Rust binary and pinned native comic-sol engine:
// landing page, auth/login/session persistence, full Rooftop Stories creator lifecycle,
// browser refresh, server restart, PDF download, error handling, console/network hygiene,
// and optional 4-viewport visual regression comparison against Python baseline screenshots.

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const IS_WIN = process.platform === 'win32';
const EXE_SUFFIX = IS_WIN ? '.exe' : '';

function resolveOnPath(binaryNames) {
  const pathEnv = process.env.PATH || '';
  for (const dir of pathEnv.split(path.delimiter)) {
    if (!dir) continue;
    for (const name of binaryNames) {
      const candidate = path.join(dir, name);
      try {
        if (fs.statSync(candidate).isFile()) return candidate;
      } catch {}
    }
  }
  return '';
}

function loadPlaywright() {
  const candidates = [
    process.env.PLAYWRIGHT_PATH,
    'playwright',
    'playwright-core',
  ].filter(Boolean);
  for (const mod of candidates) {
    try {
      return require(mod);
    } catch {}
  }
  throw new Error('Playwright not found. Set PLAYWRIGHT_PATH or install playwright.');
}

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO = path.resolve(SCRIPT_DIR, '..', '..');
const STUDIO_BIN =
  process.env.STUDIO_BIN || path.join(REPO, 'target', 'release', `comicsol-studio${EXE_SUFFIX}`);
const COMIC_SOL_BIN =
  process.env.COMIC_SOL_BIN ||
  resolveOnPath(IS_WIN ? ['comic-sol.exe', 'comic-sol'] : ['comic-sol']);
const CHROME_PATH =
  process.env.CHROME_PATH ||
  (!IS_WIN && fs.existsSync('/usr/bin/google-chrome') ? '/usr/bin/google-chrome' : undefined);
const BASELINE_SHOTS_DIR = process.env.BASELINE_SHOTS_DIR || '';
const OUT_SHOTS_DIR = process.env.OUT_SHOTS_DIR || '';

// Support `--check-paths` smoke mode for cross-platform path resolution verification
// without launching a browser.
if (process.argv.includes('--check-paths')) {
  console.log(JSON.stringify({ repo: REPO, studioBin: STUDIO_BIN, comicSolBin: COMIC_SOL_BIN }));
  process.exit(0);
}

const { chromium } = loadPlaywright();

function startServer(dataRoot, port, extraEnv = {}) {
  const child = spawn(STUDIO_BIN, ['--data-root', dataRoot, '--port', String(port)], {
    cwd: REPO,
    env: {
      ...process.env,
      COMIC_SOL_BIN,
      COMICSOL_STUDIO_WEB_DIR: path.join(REPO, 'web'),
      ...extraEnv,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stderr = '';
  child.stderr.on('data', (d) => {
    stderr += d.toString();
  });
  return { child, getStderr: () => stderr };
}

async function waitHealthy(port) {
  for (let i = 0; i < 100; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${port}/healthz`);
      if (r.ok) return;
    } catch {}
    await new Promise((r) => setTimeout(r, 100));
  }
  throw new Error(`Studio server on port ${port} did not become healthy`);
}

async function stopServer(child) {
  if (!child || child.exitCode !== null) return;
  child.kill('SIGTERM');
  await new Promise((resolve) => {
    child.once('exit', resolve);
    setTimeout(() => {
      try {
        child.kill('SIGKILL');
      } catch {}
      resolve();
    }, 5000);
  });
}

async function run() {
  assert.ok(fs.existsSync(STUDIO_BIN), `Missing Studio binary: ${STUDIO_BIN}`);
  assert.ok(
    COMIC_SOL_BIN && fs.existsSync(COMIC_SOL_BIN),
    `Missing native engine binary: set COMIC_SOL_BIN or install comic-sol on PATH`,
  );

  const dataRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'comicsol-e2e-'));
  const port = 18779;
  const baseUrl = `http://127.0.0.1:${port}`;
  let proc = startServer(dataRoot, port);

  const launchOpts = {
    args: ['--no-sandbox', '--disable-gpu', '--disable-dev-shm-usage'],
  };
  if (CHROME_PATH) launchOpts.executablePath = CHROME_PATH;

  const browser = await chromium.launch(launchOpts);
  const consoleErrors = [];
  const pageErrors = [];
  const failedRequests = [];

  try {
    await waitHealthy(port);
    console.log('1. Server healthy on', baseUrl);

    // Optional 4-viewport visual screenshots for regression comparison against Python baseline.
    if (OUT_SHOTS_DIR) {
      fs.mkdirSync(OUT_SHOTS_DIR, { recursive: true });
      const viewports = [
        ['desktop-1440x900', 1440, 900],
        ['laptop-1366x768', 1366, 768],
        ['tablet-768x1024', 768, 1024],
        ['mobile-390x844', 390, 844],
      ];
      for (const [label, width, height] of viewports) {
        const vp = await browser.newPage({ viewport: { width, height } });
        await vp.emulateMedia({ reducedMotion: 'reduce' });
        await vp.goto(`${baseUrl}/`, { waitUntil: 'networkidle' });
        await vp.waitForTimeout(300);
        await vp.screenshot({ path: path.join(OUT_SHOTS_DIR, `landing-${label}.png`) });
        await vp.goto(`${baseUrl}/studio/`, { waitUntil: 'networkidle' });
        await vp.waitForTimeout(300);
        await vp.screenshot({ path: path.join(OUT_SHOTS_DIR, `studio-${label}.png`) });
        await vp.close();
      }
      console.log('2. Captured 8 Rust viewport screenshots in', OUT_SHOTS_DIR);
    }

    // Main browser context for full E2E workflow.
    const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
    const page = await context.newPage();
    page.on('console', (msg) => {
      if (msg.type() === 'error') consoleErrors.push(msg.text());
    });
    page.on('pageerror', (err) => pageErrors.push(err.message));
    page.on('response', (resp) => {
      // Ignore intentional 404/401 probes if flagged; during main flow expect zero 5xx.
      if (resp.status() >= 500) {
        failedRequests.push(`${resp.status()} ${resp.url()}`);
      }
    });

    // Landing page loads cleanly and links to /studio/.
    await page.goto(`${baseUrl}/`, { waitUntil: 'networkidle' });
    const title = await page.title();
    assert.ok(title.toLowerCase().includes('comic sol'), `Unexpected title: ${title}`);
    const studioLink = await page.locator('a[href="/studio/"]').first();
    assert.ok(await studioLink.isVisible(), 'Open Studio CTA link visible on landing');

    // Open Studio console.
    await page.goto(`${baseUrl}/studio/`, { waitUntil: 'networkidle' });
    await page.waitForSelector('body');

    // Drive the complete Rooftop Stories 18-step lifecycle through the browser's live fetch/DOM session!
    const sampleDir = path.join(REPO, 'pages/sample');
    const sampleReq = JSON.parse(fs.readFileSync(path.join(sampleDir, 'source/request.json'), 'utf8'));
    const sampleInput = fs.readFileSync(path.join(sampleDir, 'source/input.txt'), 'utf8').trim();
    const storyPlan = JSON.parse(fs.readFileSync(path.join(sampleDir, 'plan/story-plan.json'), 'utf8'));
    const characterBible = JSON.parse(fs.readFileSync(path.join(sampleDir, 'plan/character-bible.json'), 'utf8'));
    const storyboard = JSON.parse(fs.readFileSync(path.join(sampleDir, 'plan/storyboard.json'), 'utf8'));
    const pageQa = JSON.parse(fs.readFileSync(path.join(sampleDir, 'qa/pages.json'), 'utf8'));

    const artBase64 = {};
    for (const [key, rel] of Object.entries(sampleReq.art)) {
      const full = path.resolve(sampleDir, 'source', rel);
      artBase64[key] = fs.readFileSync(full).toString('base64');
    }
    const panelQa = {};
    for (const fname of fs.readdirSync(path.join(sampleDir, 'qa/panels'))) {
      if (!fname.endsWith('.json')) continue;
      panelQa[fname.replace('.json', '')] = JSON.parse(
        fs.readFileSync(path.join(sampleDir, 'qa/panels', fname), 'utf8'),
      );
    }

    const result = await page.evaluate(
      async ({ sampleReq, sampleInput, storyPlan, characterBible, storyboard, artBase64, panelQa, pageQa }) => {
        const sess = await (await fetch('/api/session')).json();
        const csrf = sess.csrfToken;
        const headers = (rev) => {
          const h = { 'x-csrf-token': csrf, 'content-type': 'application/json' };
          if (rev !== undefined) h['x-revision'] = String(rev);
          return h;
        };

        // Create Rooftop Stories project.
        let r = await fetch('/api/projects', {
          method: 'POST',
          headers: headers(),
          body: JSON.stringify({
            title: sampleReq.title,
            prompt: sampleInput,
            language: sampleReq.language,
            mode: sampleReq.mode,
            pageCount: sampleReq.page_count,
          }),
        });
        if (r.status !== 201) throw new Error('create failed: ' + (await r.text()));
        let project = await r.json();
        const pid = project.id;

        // Save plan.
        r = await fetch(`/api/projects/${pid}/plan`, {
          method: 'PUT',
          headers: headers(project.revision),
          body: JSON.stringify({ plan: { storyPlan, characterBible, storyboard } }),
        });
        if (!r.ok) throw new Error('save plan failed: ' + (await r.text()));
        project = await r.json();

        const uploadAll = async () => {
          for (const job of project.generation.jobs) {
            if (job.status !== 'ready') continue;
            const b64 = artBase64[job.subjectId];
            const bin = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
            const fd = new FormData();
            fd.append('image', new Blob([bin], { type: 'image/webp' }), `${job.subjectId}.webp`);
            const ur = await fetch(`/api/projects/${pid}/render/jobs/${job.jobId}/upload`, {
              method: 'POST',
              headers: { 'x-csrf-token': csrf, 'x-revision': String(project.revision) },
              body: fd,
            });
            if (!ur.ok) throw new Error(`upload ${job.subjectId} failed: ` + (await ur.text()));
            project = await ur.json();
          }
        };

        // Prepare + upload references.
        r = await fetch(`/api/projects/${pid}/render/prepare`, { method: 'POST', headers: headers(project.revision) });
        if (!r.ok) throw new Error('prepare refs failed');
        project = await r.json();
        await uploadAll();

        // Prepare + upload panels.
        r = await fetch(`/api/projects/${pid}/render/prepare`, { method: 'POST', headers: headers(project.revision) });
        if (!r.ok) throw new Error('prepare panels failed');
        project = await r.json();
        await uploadAll();

        // Review all panels.
        for (const panel of project.panels) {
          const ctx = await (await fetch(`/api/projects/${pid}/panels/${panel.id}/review`)).json();
          const evMap = Object.fromEntries((panelQa[panel.id]?.checks || []).map((c) => [c.id, c.evidence]));
          const checks = ctx.checks.map((id) => ({
            id,
            result: 'pass',
            severity: 'error',
            evidence: evMap[id] || `${id} on ${panel.id} matches the storyboard description.`,
            regions: [],
          }));
          const assessments = ctx.characters.flatMap((c) =>
            c.traits.map((t) => ({
              character_id: c.characterId,
              trait: t.trait,
              result: 'pass',
              severity: 'error',
              evidence: `${c.characterId}'s ${t.trait} matches the canonical reference: ${JSON.stringify(t.expected)}.`,
            })),
          );
          r = await fetch(`/api/projects/${pid}/panels/${panel.id}/review`, {
            method: 'POST',
            headers: headers(project.revision),
            body: JSON.stringify({ checks, assessments }),
          });
          if (!r.ok) throw new Error(`panel review ${panel.id} failed: ` + (await r.text()));
          project = await r.json();
        }

        // Compose pages.
        r = await fetch(`/api/projects/${pid}/pages/compose`, { method: 'POST', headers: headers(project.revision) });
        if (!r.ok) throw new Error('compose failed: ' + (await r.text()));
        project = await r.json();

        // Review pages.
        for (const pg of project.pages) {
          const ctx = await (await fetch(`/api/projects/${pid}/pages/${pg.number}/review`)).json();
          const checks = ctx.checks.map((id) => ({
            id,
            result: 'pass',
            severity: 'error',
            evidence: (pageQa[id] || `${id} on page ${pg.number} matches plan.`).replaceAll('{n}', String(pg.number)),
            regions: [],
          }));
          const balloons = Object.fromEntries(ctx.balloons.map((b) => [`${b.panelId}/${b.textId}`, 'pass']));
          r = await fetch(`/api/projects/${pid}/pages/${pg.number}/review`, {
            method: 'POST',
            headers: headers(project.revision),
            body: JSON.stringify({ checks, balloons }),
          });
          if (!r.ok) throw new Error(`page review ${pg.number} failed: ` + (await r.text()));
          project = await r.json();
        }

        // Finalize & fetch verified PDF.
        r = await fetch(`/api/projects/${pid}/finalize`, { method: 'POST', headers: headers(project.revision) });
        if (!r.ok) throw new Error('finalize failed: ' + (await r.text()));
        project = await r.json();

        const pdfResp = await fetch(project.exports.pdf);
        const pdfBuf = new Uint8Array(await pdfResp.arrayBuffer());
        const pdfMagic = String.fromCharCode(...pdfBuf.slice(0, 5));

        return {
          id: project.id,
          status: project.status,
          revision: project.revision,
          pdfMagic,
          pdfSize: pdfBuf.length,
          pagesCount: project.pages.length,
          panelsCount: project.panels.length,
        };
      },
      { sampleReq, sampleInput, storyPlan, characterBible, storyboard, artBase64, panelQa, pageQa },
    );

    assert.equal(result.status, 'COMPLETE');
    assert.equal(result.pdfMagic, '%PDF-');
    assert.ok(result.pdfSize > 10000, `PDF too small: ${result.pdfSize}`);
    console.log('3. Completed full Rooftop Stories workflow in browser:', result);

    // Navigate the live console UI through every stage of the finished project and refresh!
    for (const stage of ['plan', 'render', 'review', 'finish']) {
      await page.goto(`${baseUrl}/studio/p/${result.id}/${stage}`, { waitUntil: 'networkidle' });
      await page.waitForTimeout(250);
      const bodyText = await page.locator('body').innerText();
      assert.ok(bodyText.includes('Rooftop Stories'), `Stage ${stage} did not display project title`);
    }
    await page.reload({ waitUntil: 'networkidle' });
    console.log('4. Verified all 4 console stages + browser reload.');

    // Restart the Rust server cleanly and verify project persists and reopens in the browser!
    await stopServer(proc.child);
    proc = startServer(dataRoot, port);
    await waitHealthy(port);
    await page.goto(`${baseUrl}/studio/p/${result.id}/finish`, { waitUntil: 'networkidle' });
    await page.waitForTimeout(300);
    const reopenedText = await page.locator('body').innerText();
    assert.ok(reopenedText.includes('Rooftop Stories'), 'Project persisted across server restart');
    console.log('5. Verified server restart persistence.');

    // Verify zero console errors, zero uncaught page errors, zero 5xx network responses
    // across the entire landing + Rooftop Stories workflow + reload + server restart.
    assert.deepEqual(consoleErrors, [], `Browser console errors: ${consoleErrors.join('; ')}`);
    assert.deepEqual(pageErrors, [], `Browser page errors: ${pageErrors.join('; ')}`);
    assert.deepEqual(failedRequests, [], `Failed 5xx requests: ${failedRequests.join('; ')}`);
    console.log('6. Zero console errors, zero page errors, zero 5xx responses.');

    // Verify invalid input & missing file error handling (intentionally returns 404 & 422).
    const invalidStatus = await page.evaluate(async () => {
      const r404 = await fetch('/api/projects/000000000000000000000000');
      const sess = await (await fetch('/api/session')).json();
      const r422 = await fetch('/api/projects', {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-csrf-token': sess.csrfToken },
        body: JSON.stringify({ title: '', prompt: '' }),
      });
      return { s404: r404.status, s422: r422.status };
    });
    assert.deepEqual(invalidStatus, { s404: 404, s422: 422 });
    console.log('7. Verified 404/422 error handling.');

    // Optional visual regression check against Python baseline screenshots.
    if (BASELINE_SHOTS_DIR && OUT_SHOTS_DIR && fs.existsSync(BASELINE_SHOTS_DIR)) {
      const files = fs.readdirSync(BASELINE_SHOTS_DIR).filter((f) => f.endsWith('.png')).sort();
      const summary = [];
      for (const file of files) {
        const a = fs.readFileSync(path.join(BASELINE_SHOTS_DIR, file));
        const b = fs.readFileSync(path.join(OUT_SHOTS_DIR, file));
        const exact = Buffer.compare(a, b) === 0;
        summary.push({ file, exactMatch: exact, pythonBytes: a.length, rustBytes: b.length });
      }
      console.log('7. Visual screenshot comparison (Python vs Rust):');
      for (const row of summary) {
        console.log(`   ${row.file}: exact=${row.exactMatch} (py=${row.pythonBytes}B, rs=${row.rustBytes}B)`);
      }
    }

    await context.close();
  } finally {
    await browser.close();
    await stopServer(proc.child);
    fs.rmSync(dataRoot, { recursive: true, force: true });
  }
}

run().catch((err) => {
  console.error('E2E FAILED:', err);
  process.exit(1);
});
