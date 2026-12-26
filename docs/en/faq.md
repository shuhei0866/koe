---
title: Koe FAQ — Voice Typing for Ubuntu on Wayland
description: Answers about Koe, an open-source AI voice input app for Ubuntu — Wayland support, offline use, typing into terminals, LLM cleanup, languages, and installation.
lang: en
permalink: /en/faq/
---

# Koe FAQ

Koe is an open-source AI voice input app for Ubuntu. Hold a key and speak: Whisper transcribes, an LLM cleans the transcript into written text, and Koe types it into the app you are using. It is built for Japanese first and works with other languages.

This page describes Koe 0.21.0 (December 2026). [日本語]({{ '/faq/' | relative_url }}) | [README](https://github.com/shuhei0866/koe/blob/main/README.en.md) | [Download](https://github.com/shuhei0866/koe/releases/latest)

## What Koe is

### Is there something like Wispr Flow, Superwhisper or Aqua Voice for Linux?

Yes. Koe is an open-source app for Ubuntu that does the same kind of job as AI dictation apps such as Wispr Flow, Superwhisper and Aqua Voice. It transcribes your speech with Whisper, has Claude, ChatGPT or Ollama add punctuation and fix recognition errors, and types the result into the focused app.

### Is Koe free?

Koe itself is free and open source under the MIT license. With whisper.cpp for recognition and Ollama for cleanup, everything runs locally and costs nothing. Cleanup with the Claude API and recognition with the OpenAI transcription API are billed by those services. If you choose ChatGPT, Koe uses your existing ChatGPT plan usage.

## Supported environments

### Does Koe work on Wayland with GNOME?

Yes. Koe runs on Ubuntu 26.04 with GNOME on Wayland. That is the environment the author uses every day and the one tested most. Koe receives the shortcut and types text through the standard GNOME desktop portals, so it works in a native Wayland session.

### Do I need ydotool, wtype, or to add myself to the input group?

No, not on Wayland. Koe does not use ydotool, wtype or uinput. It types through the desktop portals (GlobalShortcuts, RemoteDesktop and Clipboard). You allow keyboard and clipboard access in the dialogs shown at startup, and that is all.

### Does Koe work on X11?

Yes. Koe also runs in an X11 session. Passing the active window title and application name to the LLM for context-aware formatting works on X11 only.

### Does Koe work on other Ubuntu versions, KDE, other distributions, or ARM?

Only Ubuntu 26.04 with GNOME on Wayland on x86_64 has been verified. Other Ubuntu versions, other desktop environments such as KDE, and other distributions may work but have not been tested. The .deb package and the pre-built binary are x86_64 only; there is no ARM build. If you try another setup, please report the result in an [issue](https://github.com/shuhei0866/koe/issues).

### Can I use Koe without a GPU?

Yes. Without a GPU, Koe runs speech recognition on the CPU. The default model (large-v3) is slow on a CPU, so a lighter 574 MB model is also available. The first screen checks for a GPU and marks the one that suits your machine. If local recognition is too heavy for your machine, you can switch recognition alone to the OpenAI transcription API. With a GPU, Koe uses it through Vulkan.

### Which Whisper model should I use?

With a GPU, use the high-accuracy large-v3 (3.1 GB); without one, use the lighter quantized large-v3-turbo (574 MB). Koe downloads either with one button, and you can switch later. Other Whisper models in whisper.cpp (ggml) format work too if you point Koe at the file, and you can copy files onto a machine with no network access. Non-Whisper models such as Parakeet are not supported.

### Which microphone does Koe use?

Koe records from the system default input device. To use another microphone, switch the input device in GNOME Settings under Sound.

## Typing

### Can I dictate into a terminal or Claude Code?

Yes. Koe types into whichever app has focus, so it works in terminals (including Claude Code running in one), browsers and editors. On Wayland, Koe picks the paste shortcut for the target: Ctrl+Shift+V for terminals (Ptyxis, GNOME Terminal, Ghostty, kitty and others) and Ctrl+V elsewhere. This automatic switch needs the bundled GNOME Shell extension; without it Koe sends Ctrl+V. You can also fix the shortcut in the config.

### Does the hotkey work no matter which app is in front?

Yes. Koe's shortcut is global, so the same key starts recording whichever window has focus. The default key is F9. On GNOME Wayland you can change it in Settings → Keyboard → View and Customize Shortcuts. On X11, change it in `koe settings`. You can choose push-to-talk (record while held) or toggle (press to start and stop).

### Does Koe handle non-ASCII and multi-line text?

Yes. On Wayland, Koe pastes Japanese and multi-line text through the clipboard, so the text arrives intact instead of being typed one character at a time.

### Does Koe overwrite my clipboard?

Yes, when it pastes Japanese or multi-line text on Wayland. Koe pastes through the clipboard, so afterwards the clipboard holds the transcribed text. Koe never reads what was there before.

### Can I see the text while I am still speaking?

Yes. While you record, an overlay shows what has been recognized so far. This live view works only when local whisper.cpp recognition runs on a GPU (it is not shown while recognizing on the CPU). On GNOME Wayland it also needs the bundled GNOME Shell extension. Only the final text, after you stop recording, is typed into the app.

### If transcription worked but no text appeared, is what I said lost?

No. Koe saves the raw transcript and the cleaned-up text in its history, so you can get the text back from the History page in Settings even when typing failed.

## Cleanup and accuracy

### Does Koe add punctuation automatically?

Yes. Koe sends the transcript to an LLM (Claude, ChatGPT or Ollama), which adds punctuation and fixes recognition errors before the text is typed. What arrives is written prose, not a raw transcript.

### Does Koe remove filler words?

With ChatGPT, Koe instructs the model to remove obvious fillers and repetitions. With Claude and Ollama, the instructions cover fixing recognition errors and adding punctuation, and do not explicitly ask for filler removal.

### Can I make it write technical terms the way I want?

Yes. Koe has a term dictionary where you declare "misrecognized → correct" pairs, and they are applied to every transcript. With Claude as the cleanup engine, Koe also learns corrected terms and context on its own and uses them for later recognition and cleanup.

### Does Koe avoid Whisper typing sentences when I said nothing?

Yes. Koe removes silence with Silero VAD before recognition, which prevents Whisper from inventing text for a silent recording. The VAD model is installed together with the Whisper model when you download it from Koe.

### Does Koe work for languages other than Japanese?

Yes. The recognition language is a config setting and can be any language Whisper supports. The default is Japanese, and Japanese is what the author tests daily. The language is fixed to the one you set rather than auto-detected, so your speech is not transcribed as a different language.

### Can I point the LLM cleanup at my own Ollama server or an API gateway?

Yes. For Ollama you set the host address and the model, and for the Claude API you can change the base URL to an internal gateway. The cleanup engine is one of Claude, ChatGPT or Ollama; there is currently no setting to turn cleanup off. When cleanup is not available, for example without an API key, Koe types the transcript with only the dictionary applied.

## Privacy

### Can Koe run fully offline, without sending audio to the cloud?

Yes. With whisper.cpp for recognition and Ollama running on the same machine (the default) for cleanup, Koe sends neither audio nor text off your machine, and needs no API key. If you point Ollama at another machine, what the cleanup uses is sent to that machine.

### What data leaves my machine?

It depends on the engines you choose.

| Setup | Sent externally |
|---|---|
| whisper.cpp + Ollama | Nothing (when Ollama runs on the same machine, the default) |
| whisper.cpp + ChatGPT | Dictionary-corrected text and fixed formatting instructions (to OpenAI) |
| whisper.cpp + Claude API | The transcript, your term dictionary and the learned memory (to Anthropic). On X11, the active window title and app name are sent too |
| Any setup using the OpenAI transcription API | Audio and the list of learned terms (to OpenAI). If cleanup uses Claude or ChatGPT, what the rows above list is also sent to that service |

To stop sending window information, start Koe with `koe --no-context`. The full table is in the [Privacy section of the README](https://github.com/shuhei0866/koe/blob/main/README.en.md#privacy).

### Does Koe read my screen or my clipboard?

No. Koe asks the desktop only for keyboard and clipboard access, not for screen or pointer access. It does not read what was already on your clipboard.

### Does Koe keep recordings of my voice?

No. Dictation audio is not saved. The history keeps only the raw transcript and the cleaned-up text. Meeting transcription does not keep the raw audio (WAV) on disk either.

## Setup

### How do I install Koe?

Download the .deb from [Releases](https://github.com/shuhei0866/koe/releases/latest) and install it with `sudo apt install ./koe_*_amd64.deb`. It brings the required libraries, a systemd user unit, dictionaries and the GNOME Shell extension. Open Koe from the app list to download a Whisper model with one button. The settings window is in Japanese. There is no Flatpak, Snap or PPA. A pre-built binary (tar.gz) and building from source are also supported. See the [README](https://github.com/shuhei0866/koe/blob/main/README.en.md#your-first-sentence).

### Can I use my ChatGPT subscription? Do I need an API key?

With a ChatGPT plan you need no API key. Choose ChatGPT as the cleanup engine in Settings and authorize plan usage in your browser. Claude needs an Anthropic API key. The whisper.cpp + Ollama setup needs no key at all.

### Can Koe start automatically at login?

Yes. If you installed the .deb, run `systemctl --user enable --now koe`.

### Can I stop the permission dialog from coming back?

Yes. In v0.20.0 and later, keep "Remember This Selection" ticked in the dialog that asks for keyboard and clipboard access. Koe then gets its permission back without a dialog after you unlock the screen or restart Koe. If you untick it, Koe asks each time.

### The key does nothing, or no text appears. What should I do?

In most cases, restarting both desktop portal services together and then restarting Koe fixes it.

```bash
systemctl --user restart xdg-desktop-portal-gnome xdg-desktop-portal
systemctl --user restart koe
```

Do not restart `xdg-desktop-portal` alone: the shortcut registers successfully but key presses stop reaching Koe.

If you installed v0.20.0 or earlier and still use right Super, GNOME takes that key for the Activities overview, so recording never starts. In GNOME Settings → Keyboard → View and Customize Shortcuts, change the Koe key to F9 or another ordinary key. See [Troubleshooting](https://github.com/shuhei0866/koe/blob/main/README.en.md#troubleshooting-gnome-wayland) for each symptom.

## More

### Can Koe transcribe Zoom or Teams meetings?

Yes. Koe detects when Zoom, Slack, Teams, Discord or a browser starts using the microphone and asks through a notification before it starts. It transcribes your voice (microphone) and the other side (system audio) separately and saves the meeting as Markdown when it ends. It never starts recording on its own.

### Where can I report what worked or what did not?

Open a [GitHub issue](https://github.com/shuhei0866/koe/issues/new?title=Koe+trial+feedback) with your Ubuntu version and the app you dictated into. One line is enough; no logs or audio are needed.
