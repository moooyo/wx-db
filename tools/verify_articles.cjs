// Optional real-browser companion to verify_articles.py. Playwright Core
// uses an isolated temporary profile, never the owner's browser session.
const { chromium } = require('playwright-core');
const assert = require('node:assert/strict');

async function verify(base, executablePath) {
  assert.match(base, /^http:\/\/127\.0\.0\.1:\d+\/$/);
  const browser = await chromium.launch({executablePath, headless: true});
  try {
    for (const width of [1280, 390]) {
      const context = await browser.newContext({viewport:{width,height:840}, serviceWorkers:'block'});
      const external = [], errors = [];
      await context.route('**/*', route => {
        const url = route.request().url();
        if (url.startsWith(base)) return route.continue();
        external.push(url);
        return route.abort();
      });
      const page = await context.newPage();
      page.setDefaultTimeout(8000);
      page.on('pageerror', err => errors.push(err.message));
      page.on('console', msg => { if (msg.type() === 'error') errors.push(msg.text()); });
      await page.goto(base);
      await page.locator('#articles').click();
      await page.locator('.hit').waitFor();
      await page.locator('#text').fill('离线 Rustnotes');
      await page.locator('#publisher').fill('press');
      await page.locator('#go').click();
      await page.locator('.hit').click();
      const reader = page.locator('#reader');
      await reader.getByText('Post 2', {exact:true}).waitFor();
      const img = reader.locator('img');
      await img.scrollIntoViewIfNeeded();
      await page.waitForFunction(() => document.querySelector('#reader img')?.naturalWidth === 1);
      assert.match(await reader.innerText(), /<strong>literal<\/strong>/);
      assert.match(await reader.innerText(), /not bound locally · slot img:1/i);
      assert.equal(await reader.locator('a[href], script, iframe, [src^="https:"]').count(), 0);
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
      await reader.getByText('Previous version', {exact:true}).click();
      await reader.getByText('oldedition', {exact:true}).waitFor();
      await reader.getByText('Next version', {exact:true}).click();
      await reader.getByText('Post 2', {exact:true}).waitFor();
      await page.goBack();
      await reader.getByText('oldedition', {exact:true}).waitFor();
      assert.deepEqual(external, []);
      assert.deepEqual(errors, []);
      console.log(`Chromium ${width}px: text, history, gaps, local image and zero external requests passed.`);
      await context.close();
    }
  } finally {
    await browser.close();
  }
}
// Capture a real Chromium multipart envelope from a synthetic page. The
// browser never contacts a source service, even while creating the fixture.
async function savePage(executablePath, image, destination) {
  const browser = await chromium.launch({executablePath, headless: true});
  try {
    const page = await browser.newPage({serviceWorkers:'block'});
    const origin = 'https://example.invalid';
    await page.route('**/*', route => {
      const url = route.request().url();
      if (url === origin + '/post') return route.fulfill({contentType:'text/html; charset=utf-8',
        body:'<!doctype html><meta charset="utf-8"><h1 id="activity-name">Saved page</h1>' +
          '<div id="js_content"><p>网页归档 chromiumfixture</p><img src="/image"><img src="/image"></div>'});
      if (url === origin + '/image') return route.fulfill({contentType:'image/png', path:image});
      return route.abort();
    });
    await page.goto(origin + '/post', {timeout:10000});
    assert.deepEqual(await page.locator('img').evaluateAll(items => items.map(i => i.naturalWidth)), [1,1]);
    const session = await page.context().newCDPSession(page);
    const {data} = await session.send('Page.captureSnapshot', {format:'mhtml'});
    require('node:fs').writeFileSync(destination, data, {flag:'wx'});
  } finally {
    await browser.close();
  }
}
const action = process.argv[2] === '--save-page' ? savePage(...process.argv.slice(3)) : verify(...process.argv.slice(2));
action.catch(err => {console.error(err); process.exitCode=1;});
