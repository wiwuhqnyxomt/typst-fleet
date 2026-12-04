// Loads the standalone fleet harness from the clone origin and dumps
// the phase log — isolates deployed-asset boot failures from the
// editor integration.
import { chromium } from "playwright";

const URL = "http://localhost:8090/assets/tw-fleet/standalone.html";
const browser = await chromium.launch();
const page = await browser.newPage();
page.on("console", (m) => {
  if (!m.text().startsWith("[worker]")) console.log("[console]", m.type(), m.text().slice(0, 200));
});
page.on("pageerror", (e) => console.log("[pageerror]", String(e).slice(0, 300)));

await page.goto(URL, { waitUntil: "domcontentloaded" });
try {
  await page.waitForFunction(
    () => document.getElementById("verdict")?.textContent?.startsWith("STANDALONE_"),
    { timeout: 45000 },
  );
} catch {
  console.log("verdict timeout — dumping whatever we have");
}
console.log("VERDICT:", await page.locator("#verdict").textContent());
console.log("--- log ---");
console.log(await page.locator("#log").textContent());
await browser.close();
