# Article Capture Trial Handoff — 2026-12-18

## Delivered and verified

- `7a75174` separated low-rate image refill from original-page capture. Refill reads archived HTML and does not request the original article again.
- `c2cffd9` and `6d3e17f` added shared HTTP pacing, redirect accounting, source cooldowns, and ordinary capture at up to two article attempts per minute. `6605fbc` fixed the empty verification-container false positive, stopped raw keyword matches alone from pausing a source, and added bounded classification diagnostics without URLs or response text.
- The Linux workspace suite passed 190 tests on `6605fbc`. That revision was deployed. The final read-only production check found the container running without restarts, sync status returning HTTP 200, image refill still configured at 600 seconds, and the original trial-stop timer still enabled.
- A post-deployment ordinary capture round logged `blocked` with `evidence=notice_prompt`. This means the parser found verification-related text in a recognized notice area, not just a keyword somewhere in the raw HTML. The response was not retained, so its exact contents and the upstream reason are unverified. No successful ordinary capture was observed in the checked window.

## Open items and continuation

- Ordinary capture is under a 24-hour source cooldown from the resumed round. Recheck after approximately **2026-12-19 10:00 UTC+08:00**, allowing a few minutes for the next eligible round. Do not clear the cooldown or restart the service merely to trigger a request. Image refill has independent scheduling and may continue during the source cooldown.
- The original 48-hour trial ends **2026-12-20 09:36:36 UTC+08:00**. `wx-db-article-capture-trial-stop.timer` is configured to disable ordinary capture and recreate only the archive service, keeping image refill enabled. Timer execution has not yet been observed; verify it after expiry. Do not extend or re-enable the trial without a new decision.
- From the production Compose directory, inspect only aggregate diagnostics: `docker compose logs --since 30m wx-db 2>&1 | grep -E '^.*\[(article-capture|article-refill|article-classify)\]'`. A silent interval is not a successful attempt. Check the cutoff with `systemctl show wx-db-article-capture-trial-stop.timer -p ActiveState -p NextElapseUSecRealtime` and, after expiry, `systemctl show wx-db-article-capture-trial-stop.service -p Result -p ExecMainStatus`.
- After expiry, `docker compose exec -T wx-db sh -c 'printf "capture=%s refill=%s\n" "${WX_DB_AUTO_FETCH_ARTICLES_SECS:-0}" "${WX_DB_AUTO_REFILL_ARTICLE_IMAGES_SECS:-0}"'` should report `capture=0 refill=600`. If `notice_prompt` recurs before expiry, leave the safeguard in place; report the confirmed signal and the limits of the evidence rather than retrying to test the platform's threshold.
