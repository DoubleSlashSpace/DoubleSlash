package com.doubleslash.client

import android.content.Context
import com.doubleslash.client.ui.DEFAULT_ROOM_LIST_ORDER_JSON
import kotlinx.serialization.json.*

/**
 * Preferences that live on this device only.
 *
 * The desktop persists about sixty settings through its Qt settings model,
 * which is behind the `qt-ui` feature and unavailable here. Rather than port
 * that, this holds the handful that mean something on a phone — the rest of
 * the desktop's list is device pickers, window geometry and tray behaviour
 * that a phone either decides for itself or does not have.
 *
 * The display name is deliberately *not* here: peers keep their own copy of
 * it, so it belongs on the identity's own peer record where every outbound
 * message already reads it from, not in a local preferences file.
 */
class AppSettings(context: Context) {

    /** Portable preferences only; OS permission grants and legal acceptance
     * must be established separately on the destination device. */
    fun backupValues(): JsonObject = buildJsonObject {
        put("voice_activation", voiceActivation)
        put("input_gain", inputGain)
        put("output_gain", outputGain)
        put("noise_strength", noiseStrength)
        put("voice_bitrate", voiceBitrate)
        put("decoder_complexity", decoderComplexity)
        put("theme", theme)
        put("skin", skin)
        put("font_scale_percent", fontScalePercent)
        put("time_format", timeFormat)
        put("file_offer_ttl_secs", fileOfferTtlSecs)
        put("room_list_order", roomListOrderJson)
        put("room_message_alerts", roomMessageAlertsJson(roomMessageAlerts))
    }

    fun restoreValues(values: JsonObject) {
        (values["voice_activation"] as? JsonPrimitive)?.booleanOrNull?.let { voiceActivation = it }
        (values["input_gain"] as? JsonPrimitive)?.intOrNull?.let { inputGain = it }
        (values["output_gain"] as? JsonPrimitive)?.intOrNull?.let { outputGain = it }
        (values["noise_strength"] as? JsonPrimitive)?.intOrNull?.let { noiseStrength = it }
        (values["voice_bitrate"] as? JsonPrimitive)?.intOrNull?.let { voiceBitrate = it }
        (values["decoder_complexity"] as? JsonPrimitive)?.intOrNull?.let { decoderComplexity = it }
        (values["theme"] as? JsonPrimitive)?.contentOrNull?.takeIf { it in listOf(THEME_SYSTEM, THEME_LIGHT, THEME_DARK) }?.let { theme = it }
        (values["skin"] as? JsonPrimitive)?.contentOrNull?.let { skin = it }
        (values["font_scale_percent"] as? JsonPrimitive)?.intOrNull?.let { fontScalePercent = it }
        (values["time_format"] as? JsonPrimitive)?.contentOrNull?.let { timeFormat = it }
        (values["file_offer_ttl_secs"] as? JsonPrimitive)?.intOrNull?.let { fileOfferTtlSecs = it }
        (values["room_list_order"] as? JsonPrimitive)?.contentOrNull?.let { roomListOrderJson = it }
        (values["room_message_alerts"] as? JsonPrimitive)?.contentOrNull?.let {
            roomMessageAlerts = parseRoomMessageAlerts(it)
        }
    }

    private val prefs =
        context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    /** Which camera a video call opens with. */
    var frontCamera: Boolean
        get() = prefs.getBoolean(KEY_FRONT_CAMERA, true)
        set(value) = prefs.edit().putBoolean(KEY_FRONT_CAMERA, value).apply()

    /**
     * Whether the mic gates on speech rather than staying open.
     *
     * On by default, matching the core: an always-open mic on a phone in a
     * pocket is both a battery cost and a privacy one.
     */
    var voiceActivation: Boolean
        get() = prefs.getBoolean(KEY_VOICE_ACTIVATION, true)
        set(value) = prefs.edit().putBoolean(KEY_VOICE_ACTIVATION, value).apply()

    /** Microphone gain, 0-200 where 100 is unity. */
    var inputGain: Int
        get() = prefs.getInt(KEY_INPUT_GAIN, 100)
        set(value) = prefs.edit().putInt(KEY_INPUT_GAIN, value.coerceIn(0, 200)).apply()

    /** Speaker gain, 0-200 where 100 is unity. */
    var outputGain: Int
        get() = prefs.getInt(KEY_OUTPUT_GAIN, 100)
        set(value) = prefs.edit().putInt(KEY_OUTPUT_GAIN, value.coerceIn(0, 200)).apply()

    /**
     * Play voice out of the loudspeaker rather than the earpiece.
     *
     * On by default, because that is where audio went before routing was
     * controllable at all: every stream was Usage::Media and therefore always
     * on the loudspeaker. Defaulting to the earpiece silently moves audio to a
     * speaker the user is not holding to their ear, which reads as the app
     * having gone silent. Earpiece is the opt-in. An attached headset
     * overrides this either way — see [AudioRouter].
     */
    var speakerphone: Boolean
        get() = prefs.getBoolean(KEY_SPEAKERPHONE, true)
        set(value) = prefs.edit().putBoolean(KEY_SPEAKERPHONE, value).apply()

    /** Noise gate: 0 off, 1 mild, 2 moderate, 3 aggressive, 4 max. */
    var noiseStrength: Int
        get() = prefs.getInt(KEY_NOISE_STRENGTH, 2)
        set(value) = prefs.edit().putInt(KEY_NOISE_STRENGTH, value.coerceIn(0, 4)).apply()

    /**
     * Outgoing Opus bitrate ceiling in bits per second.
     *
     * A ceiling, not a target: the core lowers the live rate under packet
     * loss regardless of what is set here.
     */
    var voiceBitrate: Int
        get() = prefs.getInt(KEY_VOICE_BITRATE, 32_000)
        set(value) = prefs.edit().putInt(KEY_VOICE_BITRATE, value.coerceIn(8_000, 128_000)).apply()

    /**
     * Opus decoder complexity, 0–10. 5 is Deep PLC. 6 adds LACE and 7–10 add
     * NOLACE. Local to this phone: other clients decode the same packets.
     */
    var decoderComplexity: Int
        get() = prefs.getInt(KEY_DECODER_COMPLEXITY, DECODER_COMPLEXITY_DEFAULT)
            .coerceIn(DECODER_COMPLEXITY_MIN, DECODER_COMPLEXITY_MAX)
        set(value) = prefs.edit()
            .putInt(
                KEY_DECODER_COMPLEXITY,
                value.coerceIn(DECODER_COMPLEXITY_MIN, DECODER_COMPLEXITY_MAX),
            )
            .apply()

    /** "system", "light" or "dark". */
    var theme: String
        get() = prefs.getString(KEY_THEME, THEME_SYSTEM) ?: THEME_SYSTEM
        set(value) = prefs.edit().putString(KEY_THEME, value).apply()

    /**
     * Text size adjustment in percent, from [FONT_SCALE_PERCENT_MIN] to
     * [FONT_SCALE_PERCENT_MAX]. 0 is the designed size. Not part of [skin]:
     * copying a skin does not copy this.
     */
    var fontScalePercent: Int
        get() = prefs.getInt(KEY_FONT_SCALE, 0).coerceIn(FONT_SCALE_PERCENT_MIN, FONT_SCALE_PERCENT_MAX)
        set(value) = prefs.edit()
            .putInt(KEY_FONT_SCALE, value.coerceIn(FONT_SCALE_PERCENT_MIN, FONT_SCALE_PERCENT_MAX))
            .apply()

    /**
     * Chat date and time layout. Same ids as the desktop `time_format`.
     * Not part of [skin].
     */
    var timeFormat: String
        get() = DateTimeFormats.normalize(prefs.getString(KEY_TIME_FORMAT, DateTimeFormats.DEFAULT))
        set(value) = prefs.edit()
            .putString(KEY_TIME_FORMAT, DateTimeFormats.normalize(value))
            .apply()

    /**
     * How long a file this device shares can still be started, in seconds.
     * Same choices as the desktop `file_offer_ttl_secs`. Not part of [skin].
     */
    var fileOfferTtlSecs: Int
        get() = normalizeFileOfferTtlSecs(prefs.getInt(KEY_FILE_OFFER_TTL, FILE_OFFER_TTL_DEFAULT_SECS))
        set(value) = prefs.edit()
            .putInt(KEY_FILE_OFFER_TTL, normalizeFileOfferTtlSecs(value))
            .apply()

    /**
     * The skin: colour overrides on the theme, as the portable skin JSON the
     * desktop reads too (see `ui/Skin.kt`). Empty means the built-in palette.
     */
    var skin: String
        get() = prefs.getString(KEY_SKIN, "") ?: ""
        set(value) = prefs.edit().putString(KEY_SKIN, value).apply()

    /**
     * Rooms list order, the same JSON the desktop stores as `room_list_order_json`:
     * name or people count in either direction, a manual order, rooms kept
     * at the top of their group, which supernodes are folded, and the supernode
     * row order (`nodes`, name A–Z until moved).
     */
    var roomListOrderJson: String
        get() = prefs.getString(KEY_ROOM_LIST_ORDER, DEFAULT_ROOM_LIST_ORDER_JSON)
            ?: DEFAULT_ROOM_LIST_ORDER_JSON
        set(value) = prefs.edit().putString(KEY_ROOM_LIST_ORDER, value).apply()

    /**
     * Room ids whose text messages raise an alert. Empty means every room is
     * muted. The same JSON array the desktop stores as `room_message_alerts_json`,
     * keyed by room id alone.
     */
    var roomMessageAlerts: Set<String>
        get() = parseRoomMessageAlerts(prefs.getString(KEY_ROOM_MESSAGE_ALERTS, "[]"))
        set(value) {
            prefs.edit().putString(KEY_ROOM_MESSAGE_ALERTS, roomMessageAlertsJson(value)).apply()
        }

    /**
     * The [Legal.TERMS_VERSION] last accepted on this device, or 0.
     *
     * Play requires terms before user-generated content. Bumping
     * [Legal.TERMS_VERSION] re-prompts.
     */
    var acceptedTermsVersion: Int
        get() = prefs.getInt(KEY_ACCEPTED_TERMS, 0)
        set(value) = prefs.edit().putInt(KEY_ACCEPTED_TERMS, value).apply()

    /** True after the notification-permission explanation has been shown. */
    var notificationRationaleShown: Boolean
        get() = prefs.getBoolean(KEY_NOTIFICATION_RATIONALE, false)
        set(value) = prefs.edit().putBoolean(KEY_NOTIFICATION_RATIONALE, value).apply()

    /** The camera id the core expects for the current preference. */
    val cameraDeviceId: String
        get() = if (frontCamera) "android:front" else "android:back"

    companion object {
        const val THEME_SYSTEM = "system"
        const val THEME_LIGHT = "light"
        const val THEME_DARK = "dark"

        const val DECODER_COMPLEXITY_MIN = 0
        const val DECODER_COMPLEXITY_MAX = 10

        /** Deep PLC. LACE is 6 and NOLACE starts at 7. */
        const val DECODER_COMPLEXITY_DEFAULT = 5

        /** Same four bands as the desktop caption and `decoder_complexity_label`. */
        fun decoderComplexityLabel(value: Int): String = when (
            value.coerceIn(DECODER_COMPLEXITY_MIN, DECODER_COMPLEXITY_MAX)
        ) {
            in 0..4 -> "Basic concealment"
            5 -> "Deep PLC"
            6 -> "Deep PLC and LACE"
            else -> "Deep PLC and NOLACE"
        }

        /** Half the designed size. */
        const val FONT_SCALE_PERCENT_MIN = -50

        /** Three times the designed size. */
        const val FONT_SCALE_PERCENT_MAX = 200

        private const val PREFS_NAME = "app_settings"
        private const val KEY_FRONT_CAMERA = "front_camera"
        private const val KEY_VOICE_ACTIVATION = "voice_activation"
        private const val KEY_THEME = "theme"
        private const val KEY_SKIN = "skin"
        private const val KEY_FONT_SCALE = "font_scale_percent"
        private const val KEY_TIME_FORMAT = "time_format"
        private const val KEY_FILE_OFFER_TTL = "file_offer_ttl_secs"

        /** Same as file_transfer::FILE_OFFER_TTL_CHOICES_SECS. */
        val FILE_OFFER_TTL_CHOICES = listOf(
            900 to "15 minutes",
            3_600 to "1 hour",
            21_600 to "6 hours",
            86_400 to "24 hours",
            604_800 to "7 days",
        )

        const val FILE_OFFER_TTL_DEFAULT_SECS = 3_600

        fun normalizeFileOfferTtlSecs(value: Int): Int =
            if (FILE_OFFER_TTL_CHOICES.any { it.first == value }) value else FILE_OFFER_TTL_DEFAULT_SECS
        private const val KEY_ROOM_LIST_ORDER = "room_list_order"
        private const val KEY_ROOM_MESSAGE_ALERTS = "room_message_alerts"
        private const val KEY_INPUT_GAIN = "input_gain"
        private const val KEY_OUTPUT_GAIN = "output_gain"
        private const val KEY_NOISE_STRENGTH = "noise_strength"
        private const val KEY_SPEAKERPHONE = "speakerphone"
        private const val KEY_VOICE_BITRATE = "voice_bitrate"
        private const val KEY_DECODER_COMPLEXITY = "decoder_complexity"
        private const val KEY_ACCEPTED_TERMS = "accepted_terms_version"
        private const val KEY_NOTIFICATION_RATIONALE = "notification_rationale_shown"
    }
}

/**
 * Room ids from the device's message-alert setting.
 *
 * A JSON array of room ids. Missing, blank, or unreadable input mutes every
 * room. Blank entries are dropped.
 */
fun parseRoomMessageAlerts(raw: String?): Set<String> {
    if (raw.isNullOrBlank()) return emptySet()
    val array = runCatching { Json.parseToJsonElement(raw) }.getOrNull() as? JsonArray
        ?: return emptySet()
    return array.mapNotNull { element ->
        (element as? JsonPrimitive)?.contentOrNull?.takeIf { it.isNotEmpty() }
    }.toSet()
}

/** The JSON array [parseRoomMessageAlerts] reads back. */
fun roomMessageAlertsJson(ids: Set<String>): String =
    JsonArray(ids.map { JsonPrimitive(it) }).toString()
