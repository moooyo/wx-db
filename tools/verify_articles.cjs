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
verify(process.argv[2],process.argv[3]).catch(err => {console.error(err); process.exitCode=1;});
