# Vista's yt-dlp plugin (Android). YouTube's player script has to be
# prepared before yt-dlp can solve its challenges, which takes QuickJS
# seconds on a phone, for every video. yt-dlp can keep the prepared script in
# its cache but leaves that off, as it never deletes old copies; Vista
# turns it on and deletes them itself (ytdlp/android.rs).
import os
import threading


try:
    from yt_dlp.extractor.youtube.jsc._builtin.ejs import EJSBaseJCP

    EJSBaseJCP._ENABLE_PREPROCESSED_PLAYER_CACHE = True
    _solve = EJSBaseJCP._real_bulk_solve
    _preparing = threading.Lock()

    def _solve_once(self, requests, /):
        # A tap and a prefetch can both miss the same prepared player.
        # Only serialize cold preparation. yt-dlp checks its cache again
        # inside _solve, after the first request has finished writing it.
        requests = list(requests)
        cache = self.ie.cache
        if cache.enabled and any(not os.path.isfile(cache._get_cache_fn(
                self._CACHE_SECTION, f'player:{r.input.player_url}', 'json')) for r in requests):
            with _preparing:
                results = list(_solve(self, requests))
            yield from results
        else:
            yield from _solve(self, requests)

    EJSBaseJCP._real_bulk_solve = _solve_once
except Exception:
    # A yt-dlp that moved things around still works, just without the cache.
    pass
