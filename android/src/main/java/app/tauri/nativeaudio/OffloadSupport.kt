package app.tauri.nativeaudio

import android.media.AudioFormat
import android.media.AudioManager
import android.os.Build
import androidx.media3.common.MimeTypes
import androidx.media3.common.TrackSelectionParameters
import androidx.media3.exoplayer.ExoPlayer

/**
 * Audio offload: where the phone can, its audio chip decodes and plays the song while the CPU sleeps (screen off: the
 * usual way to listen), which saves battery. What the phone can offload is its own (`formats`): some formats gaplessly,
 * some only with a split-second gap between songs. `offloadWithGaps` (setOptions, saved) decides whether those are
 * offloaded too (on: more battery saved; off: they play the normal way, gapless). ExoPlayer leaves offload by itself
 * where it can't (another speed, a format the chip doesn't play, or an always-on sound effect: OnePlus's has no off).
 */
internal object OffloadSupport {
    /** A format the app may meet, and what the phone says about offloading it (44.1 kHz stereo, music). */
    data class FormatSupport(val format: String, val offload: Boolean, val gapless: Boolean)

    private val FORMATS = listOf("MP3" to MimeTypes.AUDIO_MPEG, "AAC" to MimeTypes.AUDIO_AAC, "FLAC" to MimeTypes.AUDIO_FLAC)

    fun formats(): List<FormatSupport> = FORMATS.map { (name, mime) ->
        val (offload, gapless) = phoneSupport(mime, 44_100, 2)
        FormatSupport(name, offload, gapless)
    }

    /** The player offloads where the phone can, and where it would cause gaps only with `offloadWithGaps`. */
    fun apply(player: ExoPlayer, offloadWithGaps: Boolean) {
        player.trackSelectionParameters = player.trackSelectionParameters.buildUpon()
            .setAudioOffloadPreferences(
                TrackSelectionParameters.AudioOffloadPreferences.Builder()
                    .setAudioOffloadMode(TrackSelectionParameters.AudioOffloadPreferences.AUDIO_OFFLOAD_MODE_ENABLED)
                    .setIsGaplessSupportRequired(!offloadWithGaps)
                    .build(),
            )
            .build()
    }

    /** What Android says for this format with music's attributes: (offload, gapless). */
    private fun phoneSupport(mime: String?, sampleRate: Int, channels: Int): Pair<Boolean, Boolean> {
        val encoding = when (mime) {
            MimeTypes.AUDIO_MPEG -> AudioFormat.ENCODING_MP3
            MimeTypes.AUDIO_AAC -> AudioFormat.ENCODING_AAC_LC
            // Android has no offload encoding for FLAC: it always plays the normal way.
            else -> return false to false
        }
        if (sampleRate <= 0) return false to false
        return try {
            val audioFormat = AudioFormat.Builder()
                .setEncoding(encoding)
                .setSampleRate(sampleRate)
                .setChannelMask(if (channels == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO)
                .build()
            val attributes = android.media.AudioAttributes.Builder()
                .setUsage(android.media.AudioAttributes.USAGE_MEDIA)
                .setContentType(android.media.AudioAttributes.CONTENT_TYPE_MUSIC)
                .build()
            when {
                Build.VERSION.SDK_INT >= 31 -> when (AudioManager.getPlaybackOffloadSupport(audioFormat, attributes)) {
                    AudioManager.PLAYBACK_OFFLOAD_GAPLESS_SUPPORTED -> true to true
                    AudioManager.PLAYBACK_OFFLOAD_SUPPORTED -> true to false
                    else -> false to false
                }
                Build.VERSION.SDK_INT >= 29 -> AudioManager.isOffloadedPlaybackSupported(audioFormat, attributes) to false
                else -> false to false
            }
        } catch (e: Exception) {
            false to false
        }
    }
}
