package dev.vista.android

import android.app.Activity
import android.app.Dialog
import android.app.PendingIntent
import android.app.PictureInPictureParams
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Rect
import android.graphics.Typeface
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.TextUtils
import android.util.Rational
import android.util.TypedValue
import android.view.Gravity
import android.view.MotionEvent
import android.view.VelocityTracker
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.Window
import android.view.WindowManager
import android.webkit.WebView
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.activity.ComponentActivity
import androidx.annotation.OptIn
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.LifecycleOwner
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.VideoSize
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DefaultDataSource
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.datasource.HttpDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.hls.HlsMediaSource
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.exoplayer.source.MergingMediaSource
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy
import androidx.media3.exoplayer.upstream.LoadErrorHandlingPolicy
import androidx.media3.session.MediaSession
import androidx.media3.ui.PlayerView
import app.tauri.annotation.InvokeArg
import org.json.JSONObject
import java.io.File
import java.util.Locale
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

@InvokeArg
class Segment {
    var start: Double = 0.0
    var end: Double = 0.0
    var category: String = ""
}

/** A video to play: Rust's `player::LoadArgs`. */
@InvokeArg
class LoadArgs {
    lateinit var id: String
    var videoUrl: String? = null
    var audioUrl: String? = null
    var muxedUrl: String? = null
    var hlsUrl: String? = null
    var headers: Map<String, String> = emptyMap()
    var start: Double = 0.0
    var title: String = ""
    var channel: String = ""
    var artwork: String? = null
    var segments: Array<Segment> = emptyArray()
    var qualities: IntArray = intArrayOf()
    var quality: Int? = null
    var retryWindowMs: Long = ChunkedDataSource.DEFAULT_RETRY_WINDOW_MS
}

@InvokeArg
class CommandArgs {
    lateinit var command: String
    var value: Double? = null
}

/**
 * Keeps a 16:9 shape across the top of the page, or fills the screen. Unless
 * it fills the screen, dragging it down moves it with the finger ([onDrag],
 * in pixels) and letting go calls [onDragEnd]: true when it went far or fast
 * enough to shrink into the mini player. Taps and sideways moves still reach
 * the player's controls.
 */
class PlayerBox(context: Context) : FrameLayout(context) {
    var filled = false
        set(value) {
            field = value
            requestLayout()
        }
    var onDrag: ((Float) -> Unit)? = null
    var onDragEnd: ((Boolean) -> Unit)? = null
    private val slop = ViewConfiguration.get(context).scaledTouchSlop
    private var downX = 0f
    private var downY = 0f
    private var dragging = false
    private var velocity: VelocityTracker? = null

    override fun onMeasure(widthMeasureSpec: Int, heightMeasureSpec: Int) {
        if (filled) return super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        val width = MeasureSpec.getSize(widthMeasureSpec)
        super.onMeasure(widthMeasureSpec, MeasureSpec.makeMeasureSpec(width * 9 / 16, MeasureSpec.EXACTLY))
    }

    /** The box moves with the finger, so speeds are measured on the screen. */
    private fun track(e: MotionEvent) {
        val onScreen = MotionEvent.obtain(e)
        onScreen.setLocation(e.rawX, e.rawY)
        velocity?.addMovement(onScreen)
        onScreen.recycle()
    }

    override fun onInterceptTouchEvent(e: MotionEvent): Boolean {
        if (filled) return false
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                downX = e.rawX
                downY = e.rawY
                dragging = false
                velocity?.recycle()
                velocity = VelocityTracker.obtain()
                track(e)
            }
            MotionEvent.ACTION_MOVE -> {
                track(e)
                val dx = e.rawX - downX
                val dy = e.rawY - downY
                if (dy > slop && dy > abs(dx) * 1.5f) {
                    dragging = true
                    parent?.requestDisallowInterceptTouchEvent(true)
                }
            }
        }
        return dragging
    }

    override fun onTouchEvent(e: MotionEvent): Boolean {
        if (!dragging) return super.onTouchEvent(e)
        track(e)
        val dy = max(0f, e.rawY - downY)
        when (e.actionMasked) {
            MotionEvent.ACTION_MOVE -> {
                translationY = dy
                onDrag?.invoke(dy)
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                velocity?.computeCurrentVelocity(1000)
                val speed = velocity?.yVelocity ?: 0f
                velocity?.recycle()
                velocity = null
                dragging = false
                // A fifth of the screen, or a flick downward.
                val far = dy > rootView.height * 0.2f || speed > 600 * resources.displayMetrics.density
                onDragEnd?.invoke(e.actionMasked == MotionEvent.ACTION_UP && far)
            }
        }
        return true
    }
}

/**
 * The native video player, laid over the top of the page where the watch
 * page leaves room for it (the page tells it when to show). It fills the
 * screen in fullscreen and picture-in-picture, keeps playing in the
 * background through [PlaybackService], and reports to the page through
 * `window.__vistaPlayer(type, data)`. Everything here runs on the main thread.
 */
@OptIn(UnstableApi::class)
object VideoPlayer {
    private lateinit var activity: ComponentActivity
    private lateinit var webView: WebView
    private lateinit var box: PlayerBox
    private lateinit var view: PlayerView
    private lateinit var titleBar: FrameLayout
    private lateinit var titleView: TextView

    var player: ExoPlayer? = null
        private set
    var session: MediaSession? = null
        private set

    private val main = Handler(Looper.getMainLooper())
    /** The sleep timer: pauses here, so it works while the page sleeps in the background. */
    private val sleep = Runnable { player?.pause() }
    private var segments: List<Segment> = emptyList()
    private var currentTitle = ""
    private var availableQualities: List<Int> = emptyList()
    private var currentQuality: Int? = null
    private var controllerVisible = false
    private var settingsDialog: Dialog? = null
    private val speeds = listOf(0.25f, 0.5f, 0.75f, 1.0f, 1.25f, 1.5f, 1.75f, 2.0f)
    private var lastPosition = 0.0
    private var lastTimeEvent = 0L
    private var shown = false
    var fullscreen = false
        private set
    private var inPip = false
    private var leftPipAt = 0L
    private var backgroundPlay = true
    private var pipAllowed = true
    /** When a drag last ended, so a late "drag" from the page can't pull the box back. */
    private var slidAt = 0L

    fun attach(activity: Activity, webView: WebView) {
        val owner = activity as? ComponentActivity ?: return
        dismissSettings()
        this.activity = owner
        this.webView = webView
        shown = false
        fullscreen = false
        inPip = false
        controllerVisible = false
        view = PlayerView(owner).apply {
            player = this@VideoPlayer.player
            setBackgroundColor(Color.BLACK)
            setShowNextButton(false)
            setShowPreviousButton(false)
            setShowSubtitleButton(false)
            setShowBuffering(PlayerView.SHOW_BUFFERING_WHEN_PLAYING)
            setFullscreenButtonClickListener { on -> setFullscreen(on) }
            setControllerVisibilityListener(
                PlayerView.ControllerVisibilityListener { vis ->
                    controllerVisible = vis == View.VISIBLE
                    updateTitleBar(animate = true)
                },
            )
        }
        // Replace Media3's built-in gear popup so Quality sits beside Speed and Audio.
        view.findViewById<View>(androidx.media3.ui.R.id.exo_settings)?.setOnClickListener {
            showSettingsMenu()
        }
        val d = owner.resources.displayMetrics.density
        val padH = (20 * d).roundToInt()
        val padTop = (16 * d).roundToInt()
        val padBottom = (28 * d).roundToInt()
        titleView = TextView(owner).apply {
            text = currentTitle
            setTextColor(Color.WHITE)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
            typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            maxLines = 2
            ellipsize = TextUtils.TruncateAt.END
            setShadowLayer(4f, 0f, 1f, 0xAA000000.toInt())
        }
        titleBar = FrameLayout(owner).apply {
            background = GradientDrawable(
                GradientDrawable.Orientation.TOP_BOTTOM,
                intArrayOf(0xCC000000.toInt(), 0x55000000, 0x00000000),
            )
            setPadding(padH, padTop, padH, padBottom)
            visibility = View.GONE
            alpha = 0f
            isClickable = false
            isFocusable = false
            addView(titleView, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        }
        ViewCompat.setOnApplyWindowInsetsListener(titleBar) { v, insets ->
            val cut = insets.getInsets(WindowInsetsCompat.Type.displayCutout())
            v.setPadding(padH + cut.left, padTop + cut.top, padH + cut.right, padBottom)
            insets
        }
        box = PlayerBox(owner).apply {
            setBackgroundColor(Color.BLACK)
            visibility = View.GONE
            addView(view, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
            addView(titleBar, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP))
            // The page follows the drag, in its own pixels, and shrinks into
            // the mini player (hiding the box) when it went far enough.
            onDrag = { y -> emit("drag", JSONObject().put("y", y / resources.displayMetrics.density)) }
            onDragEnd = { away ->
                slide(away)
                emit("dragEnd", JSONObject().put("minimize", away))
            }
        }
        val content = owner.findViewById<ViewGroup>(android.R.id.content)
        content.addView(box, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP))
        // Keep the picture-in-picture window's starting point in step with the player.
        box.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> updatePip() }

        owner.addOnPictureInPictureModeChangedListener { info ->
            inPip = info.isInPictureInPictureMode
            if (!inPip) leftPipAt = SystemClock.elapsedRealtime()
            if (inPip) dismissSettings()
            view.useController = !inPip
            box.filled = inPip || fullscreen
            updateTitleBar(animate = false)
            emit("pip", JSONObject().put("on", inPip))
        }
        // Turning the phone sideways while watching goes fullscreen, and back.
        owner.addOnConfigurationChangedListener { config ->
            if (!shown || inPip || player?.videoSize?.let { it.width < it.height } == true) return@addOnConfigurationChangedListener
            if (config.orientation == Configuration.ORIENTATION_LANDSCAPE && !fullscreen) setFullscreen(true)
            else if (config.orientation == Configuration.ORIENTATION_PORTRAIT && fullscreen) setFullscreen(false)
        }
        owner.lifecycle.addObserver(object : DefaultLifecycleObserver {
            override fun onStop(owner: LifecycleOwner) {
                dismissSettings()
                val p = player ?: return
                // Closing the picture-in-picture window means "stop watching".
                val closedPip = SystemClock.elapsedRealtime() - leftPipAt < 1500
                if (closedPip || (!backgroundPlay && !inPip)) p.pause()
                // Nobody sees the picture now: stop fetching and decoding it,
                // so the sound gets all the data and the phone stays cool.
                if (!inPip) audioOnly(true)
            }

            override fun onStart(owner: LifecycleOwner) {
                audioOnly(false)
                // The page missed the time updates while the app was away.
                state()
            }
        })
    }

    /** Turns the video track off (background) or back on. */
    private fun audioOnly(on: Boolean) {
        val p = player ?: return
        val params = p.trackSelectionParameters
        if (params.disabledTrackTypes.contains(C.TRACK_TYPE_VIDEO) == on) return
        p.trackSelectionParameters = params.buildUpon().setTrackTypeDisabled(C.TRACK_TYPE_VIDEO, on).build()
    }

    private fun visible(): Boolean = activity.lifecycle.currentState.isAtLeast(androidx.lifecycle.Lifecycle.State.STARTED)

    private fun player(): ExoPlayer =
        player ?: ExoPlayer.Builder(activity.applicationContext)
            .setAudioAttributes(
                AudioAttributes.Builder().setUsage(C.USAGE_MEDIA).setContentType(C.AUDIO_CONTENT_TYPE_MOVIE).build(),
                true,
            )
            .setHandleAudioBecomingNoisy(true)
            // Keeps the processor and Wi-Fi awake while streaming with the
            // screen off; without it the phone dozes between downloads and
            // the sound stutters.
            .setWakeMode(C.WAKE_MODE_NETWORK)
            .setSeekBackIncrementMs(10_000)
            .setSeekForwardIncrementMs(10_000)
            .build()
            .also { p ->
                p.addListener(listener)
                view.player = p
                val open = activity.packageManager.getLaunchIntentForPackage(activity.packageName)?.let {
                    PendingIntent.getActivity(activity, 0, it, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
                }
                session = MediaSession.Builder(activity.applicationContext, p)
                    .apply { if (open != null) setSessionActivity(open) }
                    .build()
                player = p
            }

    /** [ChunkedDataSource] has retried a 403 for long enough: get other links instead of asking again. */
    private val refusalsAreFinal = object : DefaultLoadErrorHandlingPolicy() {
        override fun getRetryDelayMsFor(info: LoadErrorHandlingPolicy.LoadErrorInfo): Long =
            if ((info.exception as? HttpDataSource.InvalidResponseCodeException)?.responseCode == 403) C.TIME_UNSET
            else super.getRetryDelayMsFor(info)
    }

    fun load(args: LoadArgs) {
        val p = player()
        val headers = args.headers.filterKeys { !it.equals("User-Agent", ignoreCase = true) }
        val http = DefaultHttpDataSource.Factory()
            .setUserAgent(args.headers.entries.firstOrNull { it.key.equals("User-Agent", ignoreCase = true) }?.value)
            .setDefaultRequestProperties(headers)
            .setConnectTimeoutMs(15_000)
            .setReadTimeoutMs(20_000)
            .setAllowCrossProtocolRedirects(true)
        val metadata = MediaMetadata.Builder()
            .setTitle(args.title)
            .setArtist(args.channel)
            .apply { args.artwork?.let { setArtworkUri(Uri.parse(it)) } }
            .build()
        fun item(url: String) = MediaItem.Builder().setUri(url).setMediaId(args.id).setMediaMetadata(metadata).build()
        val retryWindowMs = args.retryWindowMs.coerceIn(ChunkedDataSource.DEFAULT_RETRY_WINDOW_MS, ChunkedDataSource.MAX_RETRY_WINDOW_MS)
        val retryDeadlineMs = SystemClock.elapsedRealtime() + retryWindowMs
        val chunked = ChunkedDataSource.Factory(http, retryDeadlineMs)
        val files = DefaultDataSource.Factory(activity.applicationContext)
        // Downloads are paths in the app's folder; everything else comes from YouTube.
        fun progressive(url: String): MediaSource =
            if (url.startsWith("/")) {
                ProgressiveMediaSource.Factory(files).createMediaSource(item(Uri.fromFile(File(url)).toString()))
            } else {
                ProgressiveMediaSource.Factory(chunked).setLoadErrorHandlingPolicy(refusalsAreFinal).createMediaSource(item(url))
            }
        val source: MediaSource = when {
            args.hlsUrl != null -> HlsMediaSource.Factory(http).createMediaSource(item(args.hlsUrl!!))
            args.videoUrl != null && args.audioUrl != null -> MergingMediaSource(progressive(args.videoUrl!!), progressive(args.audioUrl!!))
            else -> progressive(args.muxedUrl ?: return)
        }
        segments = args.segments.sortedBy { it.start }
        currentTitle = args.title
        availableQualities = args.qualities.toList()
        currentQuality = args.quality
        if (::titleView.isInitialized) {
            titleView.text = currentTitle
            updateTitleBar(animate = false)
        }
        lastPosition = args.start
        view.setExtraAdGroupMarkers(
            LongArray(segments.size) { (segments[it].start * 1000).toLong() },
            BooleanArray(segments.size),
        )
        if (args.start > 0.0 && args.hlsUrl == null) {
            p.setMediaSource(source, (args.start * 1000).toLong())
        } else {
            p.setMediaSource(source)
        }
        p.prepare()
        p.playWhenReady = true
        // Lets Android keep the app alive (and show controls) while it plays.
        try {
            activity.startService(Intent(activity, PlaybackService::class.java))
        } catch (e: IllegalStateException) {
            // Started from the background; the session still works in the app.
        }
        setShown(true)
    }

    fun command(args: CommandArgs) {
        val p = player
        val value = args.value
        when (args.command) {
            "play" -> p?.play()
            "pause" -> p?.pause()
            "seek" -> if (value != null) {
                lastPosition = value
                p?.seekTo((value * 1000).toLong())
            }
            "rate" -> if (value != null) p?.setPlaybackSpeed(value.toFloat())
            "show" -> setShown(true)
            "hide" -> setShown(false)
            "stop" -> {
                main.removeCallbacks(ticker)
                dismissSettings()
                p?.stop()
                p?.clearMediaItems()
                segments = emptyList()
                currentTitle = ""
                availableQualities = emptyList()
                currentQuality = null
                if (::titleView.isInitialized) titleView.text = ""
                if (fullscreen) setFullscreen(false)
                setShown(false)
            }
            "background" -> backgroundPlay = value != 0.0
            "pip" -> {
                pipAllowed = value != 0.0
                updatePip()
            }
            "fullscreen" -> setFullscreen(value != 0.0)
            // The page is being dragged down by this many of its pixels.
            "drag" -> if (value != null && SystemClock.uptimeMillis() - slidAt > 300) {
                box.animate().cancel()
                box.translationY = (value * box.resources.displayMetrics.density).toFloat()
            }
            // The page's drag ended: 1 slides the box away, 0 back up.
            "dragEnd" -> slide(value != 0.0)
            // Seconds until pausing; 0 cancels.
            "sleep" -> {
                main.removeCallbacks(sleep)
                if (value != null && value > 0) main.postDelayed(sleep, (value * 1000).toLong())
            }
        }
    }

    private fun setShown(on: Boolean) {
        shown = on
        if (!on) dismissSettings()
        box.animate().cancel()
        box.translationY = 0f
        box.visibility = if (on) View.VISIBLE else View.GONE
        updateTitleBar(animate = false)
        updatePip()
    }

    /** Ends a drag: slides the box off the bottom (the page then hides it) or back into place. */
    private fun slide(away: Boolean) {
        slidAt = SystemClock.uptimeMillis()
        box.animate().translationY(if (away) box.rootView.height.toFloat() else 0f).setDuration(180).start()
    }

    fun setFullscreen(on: Boolean) {
        if (on == fullscreen) return
        fullscreen = on
        box.filled = on || inPip
        view.setFullscreenButtonState(on)
        val window = activity.window
        val bars = WindowCompat.getInsetsController(window, window.decorView)
        if (on) {
            bars.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            bars.hide(WindowInsetsCompat.Type.systemBars())
            val portrait = player?.videoSize?.let { it.width in 1 until it.height } == true
            if (!portrait) activity.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        } else {
            bars.show(WindowInsetsCompat.Type.systemBars())
            activity.requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
        emit("fullscreen", JSONObject().put("on", on))
        if (on && ::titleBar.isInitialized) ViewCompat.requestApplyInsets(titleBar)
        updateTitleBar(animate = false)
    }

    /** Shows the video title at the top of the player in fullscreen while controls are visible. */
    private fun updateTitleBar(animate: Boolean) {
        if (!::titleBar.isInitialized) return
        val show = shown && fullscreen && !inPip && controllerVisible && currentTitle.isNotBlank()
        titleBar.animate().cancel()
        if (show) {
            titleBar.visibility = View.VISIBLE
            if (animate) titleBar.animate().alpha(1f).setDuration(150).start()
            else titleBar.alpha = 1f
        } else if (animate && titleBar.visibility == View.VISIBLE) {
            titleBar.animate().alpha(0f).setDuration(150).withEndAction { titleBar.visibility = View.GONE }.start()
        } else {
            titleBar.alpha = 0f
            titleBar.visibility = View.GONE
        }
    }

    private fun dismissSettings() {
        settingsDialog?.dismiss()
        settingsDialog = null
    }

    private fun dp(n: Int): Int = (n * activity.resources.displayMetrics.density).roundToInt()

    private fun speedLabel(rate: Float): String =
        if (abs(rate - 1.0f) < 0.01f) "Normal" else "${rate.toString().removeSuffix(".0")}×"

    private data class AudioOption(
        val label: String,
        val selected: Boolean,
        val group: androidx.media3.common.Tracks.Group,
        val trackIndex: Int,
    )

    private fun audioOptions(): List<AudioOption> {
        val p = player ?: return emptyList()
        val out = mutableListOf<AudioOption>()
        for (group in p.currentTracks.groups) {
            if (group.type != C.TRACK_TYPE_AUDIO || !group.isSupported) continue
            for (i in 0 until group.length) {
                if (!group.isTrackSupported(i)) continue
                val fmt = group.getTrackFormat(i)
                out += AudioOption(
                    label = audioLabel(fmt, out.size + 1),
                    selected = group.isTrackSelected(i),
                    group = group,
                    trackIndex = i,
                )
            }
        }
        return out
    }

    private fun audioLabel(fmt: Format, index: Int): String {
        val parts = mutableListOf<String>()
        val name = fmt.label?.takeIf { it.isNotBlank() }
            ?: fmt.language?.takeIf { it.isNotBlank() && it != C.LANGUAGE_UNDETERMINED }?.let {
                Locale.forLanguageTag(it).displayLanguage.takeIf { d -> d.isNotBlank() } ?: it
            }
        if (name != null) parts += name
        if (fmt.bitrate != Format.NO_VALUE && fmt.bitrate > 0) parts += "${fmt.bitrate / 1000} kbps"
        return if (parts.isNotEmpty()) parts.joinToString(" · ") else if (index == 1) "Default" else "Audio $index"
    }

    /** Native dark settings sheet inside the player: Quality, Playback speed and Audio. */
    private fun showSettingsMenu() {
        if (!::activity.isInitialized || activity.isFinishing || activity.isDestroyed) return
        val p = player ?: return
        dismissSettings()
        val dialog = Dialog(activity)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        dialog.setCanceledOnTouchOutside(true)

        val card = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            background = GradientDrawable().apply {
                setColor(0xFF1C1C1E.toInt())
                cornerRadius = dp(16).toFloat()
                setStroke(dp(1), 0xFF2E2E32.toInt())
            }
            setPadding(0, dp(8), 0, dp(8))
        }
        val scroll = ScrollView(activity).apply {
            isVerticalScrollBarEnabled = false
            addView(card, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        }
        val wrapper = FrameLayout(activity).apply {
            setPadding(dp(12), dp(12), dp(12), dp(12))
            addView(scroll, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))
        }
        dialog.setContentView(wrapper)

        fun row(title: String, detail: String? = null, checked: Boolean = false, enabled: Boolean = true, onClick: (() -> Unit)? = null): View {
            val line = LinearLayout(activity).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                minimumHeight = dp(50)
                setPadding(dp(18), dp(10), dp(18), dp(10))
                if (enabled && onClick != null) {
                    val tv = TypedValue()
                    if (activity.theme.resolveAttribute(android.R.attr.selectableItemBackground, tv, true)) {
                        setBackgroundResource(tv.resourceId)
                    }
                    setOnClickListener { onClick() }
                }
            }
            if (checked) {
                line.addView(
                    TextView(activity).apply {
                        text = "✓"
                        setTextColor(Color.WHITE)
                        setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                        setPadding(0, 0, dp(12), 0)
                    },
                )
            }
            line.addView(
                TextView(activity).apply {
                    text = title
                    setTextColor(if (enabled) Color.WHITE else 0x88FFFFFF.toInt())
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                    typeface = if (checked) Typeface.DEFAULT_BOLD else Typeface.DEFAULT
                },
                LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f),
            )
            if (detail != null) {
                line.addView(
                    TextView(activity).apply {
                        text = detail
                        setTextColor(0xFFB3B3B8.toInt())
                        setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                    },
                )
            }
            return line
        }

        fun header(title: String, onBack: () -> Unit): View {
            val top = LinearLayout(activity).apply {
                orientation = LinearLayout.VERTICAL
            }
            top.addView(row("‹  $title", onClick = onBack))
            top.addView(
                View(activity).apply { setBackgroundColor(0xFF2E2E32.toInt()) },
                LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, dp(1)),
            )
            return top
        }

        lateinit var showRoot: () -> Unit

        fun showQuality() {
            card.removeAllViews()
            card.addView(header("Quality") { showRoot() })
            for (q in availableQualities) {
                card.addView(
                    row("${q}p", checked = currentQuality == q) {
                        dialog.dismiss()
                        view.hideController()
                        if (q != currentQuality) emit("quality", JSONObject().put("quality", q))
                    },
                )
            }
        }

        fun showSpeed() {
            card.removeAllViews()
            card.addView(header("Playback speed") { showRoot() })
            val current = p.playbackParameters.speed
            for (s in speeds) {
                card.addView(
                    row(speedLabel(s), checked = abs(current - s) < 0.01f) {
                        p.setPlaybackSpeed(s)
                        state()
                        dialog.dismiss()
                    },
                )
            }
        }

        fun showAudio() {
            card.removeAllViews()
            card.addView(header("Audio") { showRoot() })
            val tracks = audioOptions()
            if (tracks.isEmpty()) {
                card.addView(row("Default", checked = true, enabled = false))
                return
            }
            for (t in tracks) {
                card.addView(
                    row(t.label, checked = t.selected) {
                        val params = p.trackSelectionParameters.buildUpon()
                            .setOverrideForType(TrackSelectionOverride(t.group.mediaTrackGroup, listOf(t.trackIndex)))
                            .setTrackTypeDisabled(C.TRACK_TYPE_AUDIO, false)
                            .build()
                        p.trackSelectionParameters = params
                        dialog.dismiss()
                    },
                )
            }
        }

        showRoot = {
            card.removeAllViews()
            if (currentQuality != null || availableQualities.isNotEmpty()) {
                val qLabel = currentQuality?.let { "${it}p" } ?: "Auto"
                val canPick = availableQualities.size > 1
                card.addView(
                    row(
                        "Quality",
                        detail = if (canPick) "$qLabel  ›" else qLabel,
                        enabled = canPick,
                        onClick = if (canPick) ({ showQuality() }) else null,
                    ),
                )
            }
            card.addView(row("Playback speed", detail = "${speedLabel(p.playbackParameters.speed)}  ›") { showSpeed() })
            val tracks = audioOptions()
            val activeAudio = tracks.firstOrNull { it.selected }?.label ?: "Default"
            card.addView(
                row(
                    "Audio",
                    detail = if (tracks.size > 1) "$activeAudio  ›" else activeAudio,
                    enabled = tracks.size > 1,
                    onClick = if (tracks.size > 1) ({ showAudio() }) else null,
                ),
            )
        }

        showRoot()
        settingsDialog = dialog
        dialog.setOnDismissListener {
            if (settingsDialog === dialog) settingsDialog = null
            if (fullscreen && ::activity.isInitialized) {
                val bars = WindowCompat.getInsetsController(activity.window, activity.window.decorView)
                bars.hide(WindowInsetsCompat.Type.systemBars())
            }
        }

        val win = dialog.window
        if (win != null) {
            win.setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
            win.setDimAmount(0.55f)
            val dm = activity.resources.displayMetrics
            val maxW = min(dm.widthPixels, dp(420))
            win.setLayout(maxW, ViewGroup.LayoutParams.WRAP_CONTENT)
            win.setGravity(Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL)
            if (fullscreen) {
                win.setFlags(WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE, WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE)
            }
        }
        dialog.show()
        if (fullscreen && win != null) {
            val bars = WindowCompat.getInsetsController(win, win.decorView)
            bars.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            bars.hide(WindowInsetsCompat.Type.systemBars())
            win.clearFlags(WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE)
        }
    }

    /** Going home while a video plays on the watch page shrinks it into a small window (Android 12+). */
    private fun updatePip() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S || !::box.isInitialized) return
        val p = player
        val size = p?.videoSize ?: VideoSize.UNKNOWN
        val ratio = if (size.width > 0 && size.height > 0) {
            // Android only allows shapes between 1:2.39 and 2.39:1.
            val r = size.width.toFloat() / size.height
            if (r > 2.39f) Rational(239, 100) else if (r < 1 / 2.39f) Rational(100, 239) else Rational(size.width, size.height)
        } else {
            Rational(16, 9)
        }
        val rect = Rect()
        box.getGlobalVisibleRect(rect)
        try {
            activity.setPictureInPictureParams(
                PictureInPictureParams.Builder()
                    .setAspectRatio(ratio)
                    .setSourceRectHint(rect)
                    .setAutoEnterEnabled(pipAllowed && shown && p?.isPlaying == true)
                    .build(),
            )
        } catch (e: IllegalStateException) {
            // The activity doesn't support picture-in-picture.
        }
    }

    private val listener = object : Player.Listener {
        override fun onIsPlayingChanged(isPlaying: Boolean) {
            box.keepScreenOn = isPlaying
            main.removeCallbacks(ticker)
            if (isPlaying) main.post(ticker)
            updatePip()
            state()
        }

        override fun onPlaybackStateChanged(playbackState: Int) {
            if (playbackState == Player.STATE_ENDED && fullscreen) setFullscreen(false)
            state()
        }

        override fun onVideoSizeChanged(videoSize: VideoSize) = updatePip()

        /** Seeks from the player's own controls too: the ticker mustn't take one for playback running into a segment. */
        override fun onPositionDiscontinuity(old: Player.PositionInfo, new: Player.PositionInfo, reason: Int) {
            if (reason == Player.DISCONTINUITY_REASON_SEEK || reason == Player.DISCONTINUITY_REASON_SEEK_ADJUSTMENT) {
                lastPosition = new.positionMs / 1000.0
            }
        }

        override fun onPlayerError(error: PlaybackException) {
            emit(
                "error",
                JSONObject()
                    .put("id", player?.currentMediaItem?.mediaId ?: "")
                    .put("message", error.message ?: error.errorCodeName)
                    .put("code", error.errorCodeName)
                    .put("position", (player?.currentPosition ?: 0) / 1000.0),
            )
        }
    }

    private fun state() {
        val p = player ?: return
        emit(
            "state",
            JSONObject()
                .put("playing", p.isPlaying)
                .put("buffering", p.playbackState == Player.STATE_BUFFERING)
                .put("ended", p.playbackState == Player.STATE_ENDED)
                .put("position", p.currentPosition / 1000.0)
                .put("duration", if (p.duration == C.TIME_UNSET) JSONObject.NULL else p.duration / 1000.0)
                .put("rate", p.playbackParameters.speed.toDouble()),
        )
    }

    /** Skips SponsorBlock segments as playback reaches them, and reports the time once a second. */
    private val ticker = object : Runnable {
        override fun run() {
            val p = player ?: return
            if (!p.isPlaying) return
            main.postDelayed(this, 250)
            val pos = p.currentPosition / 1000.0
            // Only when playback runs into a segment, not when seeking into one.
            val hit = segments.firstOrNull { lastPosition < it.start + 0.5 && pos >= it.start && pos < it.end - 0.5 }
            lastPosition = pos
            if (hit != null) {
                p.seekTo((hit.end * 1000).toLong())
                lastPosition = hit.end
                emit("skip", JSONObject().put("category", hit.category).put("from", hit.start).put("to", hit.end))
            }
            val now = SystemClock.elapsedRealtime()
            // Only while the page can be seen: a hidden web view just queues them up.
            if (visible() && now - lastTimeEvent >= 1000) {
                lastTimeEvent = now
                emit(
                    "time",
                    JSONObject()
                        .put("position", pos)
                        .put("duration", if (p.duration == C.TIME_UNSET) JSONObject.NULL else p.duration / 1000.0)
                        .put("buffered", p.bufferedPosition / 1000.0),
                )
            }
        }
    }

    private fun emit(type: String, data: JSONObject) {
        if (!::webView.isInitialized) return
        webView.post {
            webView.evaluateJavascript("window.__vistaPlayer && window.__vistaPlayer(${JSONObject.quote(type)}, $data)", null)
        }
    }
}
