import { test, expect, Page } from "@playwright/test";
import { expectVideoContent, startTicketPublisher } from "../fixtures/publisher";
import { startRelay, stopRelay, RelayInfo } from "../fixtures/relay";

let relay: RelayInfo;

test.beforeAll(async () => {
  relay = await startRelay();
});

test.afterAll(async () => {
  await stopRelay(relay);
});

/** Returns how many encoded audio frames the page's player has received. */
function audioFrames(page: Page): Promise<number> {
  return page.evaluate(() => {
    const watch = document.getElementById("watch") as any;
    return watch.audio.out.stats.peek()?.frames ?? 0;
  });
}

/** Returns the loudest decoded sample over a second and a half. */
function audioPeak(page: Page): Promise<number> {
  return page.evaluate(async () => {
    const watch = document.getElementById("watch") as any;
    const root = watch.audio.out.root.peek() as AudioNode | undefined;
    if (!root) return 0;
    const analyser = root.context.createAnalyser();
    root.connect(analyser);
    const samples = new Float32Array(analyser.fftSize);
    let peak = 0;
    // The test tone beeps for a part of each second, so look for longer than one.
    for (let i = 0; i < 60; i++) {
      analyser.getFloatTimeDomainData(samples);
      for (const sample of samples) peak = Math.max(peak, Math.abs(sample));
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    root.disconnect(analyser);
    return peak;
  });
}

/**
 * The player starts muted and fetches no audio, so without a control on the
 * page the audio of a broadcast could not be heard at all.
 */
test("the sound button unmutes and mutes the viewer", async ({ page }) => {
  page.on("console", (msg) => console.log(`BROWSER [${msg.type()}]: ${msg.text()}`));
  page.on("pageerror", (err) => console.log(`BROWSER ERROR: ${err}`));

  const { publisher, ticket } = await startTicketPublisher("sound-test", "test");
  try {
    await page.goto(
      `http://localhost:${relay.httpPort}/?name=${encodeURIComponent(ticket)}`
    );
    await expectVideoContent(page.locator("moq-watch canvas"));

    const watch = page.locator("moq-watch");
    const button = page.locator("#btn-sound");
    await expect(button).toHaveText("Unmute");
    await expect(watch).toHaveJSProperty("muted", true);
    expect(await audioFrames(page)).toBe(0);

    await button.click();
    await expect(button).toHaveText("Mute");
    await expect(watch).toHaveJSProperty("muted", false);
    await expect(async () => {
      expect(await audioPeak(page)).toBeGreaterThan(0.01);
    }).toPass({ timeout: 20_000 });

    await button.click();
    await expect(button).toHaveText("Unmute");
    await expect(watch).toHaveJSProperty("muted", true);
  } finally {
    publisher.kill();
  }
});
