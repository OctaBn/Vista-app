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

# Vista asks for two of YouTube's players (ytdlp/android.rs): a fast one, and a
# slower one that needs that script and often makes the video wait for an ad
# nobody sees. yt-dlp always asks both. Here the slow one is only asked when
# the fast one has nothing to play, in the same run, so that costs no more.
FAST, SLOW = 'visionos', 'tv_samsung'


def _is_live(responses):
    return any((r.get('videoDetails') or {}).get('isLive') for r in responses)


def _playable(responses):
    """Whether the fast one has both picture and sound that can be fetched as they are.

    yt-dlp may have asked others along with it, but it drops most of what those offer.
    """
    for r in responses:
        data = r.get('streamingData') or {}
        if data.get(STREAMING_DATA_CLIENT_NAME) != FAST:
            continue
        kinds = {(f.get('mimeType') or '').split('/')[0]
                 for f in data.get('adaptiveFormats') or ()
                 if f.get('url') and not f.get('drmFamilies') and f.get('type') != 'FORMAT_STREAM_TYPE_OTF'}
        if {'video', 'audio'} <= kinds:
            return True
    return False


try:
    from yt_dlp.extractor.youtube._video import STREAMING_DATA_CLIENT_NAME, YoutubeIE
    from yt_dlp.utils import ExtractorError

    _ask = YoutubeIE._extract_player_responses

    def _ask_fast_first(self, clients, *args, **kwargs):
        if list(clients) != [FAST, SLOW]:
            return _ask(self, clients, *args, **kwargs)
        try:
            responses, players = _ask(self, [FAST], *args, **kwargs)
        except ExtractorError:
            return _ask(self, [SLOW], *args, **kwargs)
        # A livestream may only have what it needs in the other one.
        if _playable(responses) and not _is_live(responses):
            return responses, players
        try:
            more, more_players = _ask(self, [SLOW], *args, **kwargs)
        except ExtractorError:
            return responses, players
        return [*responses, *more], {**more_players, **players}

    YoutubeIE._extract_player_responses = _ask_fast_first
except Exception:
    # Then both are asked, as before.
    pass
