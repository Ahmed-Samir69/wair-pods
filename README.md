<!-- release: v0.5.3 -->
<p align="center"><img src="docs/logo.png" width="128" alt="wair-pods logo"></p>

<h1 align="center">wair-pods</h1>

<p align="center">A free, open-source app that brings your AirPods' features to Windows 10 and 11.</p>

<div align="center">

[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue.svg)](LICENSE)
[![Latest release](https://img.shields.io/github/v/release/Yurcek/wair-pods)](https://github.com/Yurcek/wair-pods/releases/latest)
![Windows 10/11 x64](https://img.shields.io/badge/Windows%2010%2F11-x64-0078D4)
[![Support on Ko-fi](https://img.shields.io/badge/Ko--fi-support-FF5E5B?logo=kofi&logoColor=white)](https://ko-fi.com/yurcek)

</div>

> [!TIP]
> **No Test Mode. No Secure Boot changes.** Most AirPods apps for Windows ask you to switch Windows into Test Mode to get all their features, which lowers your PC's security. wair-pods doesn't: you install it like any other app, and Secure Boot stays on. To our knowledge, wair-pods is the only AirPods app for Windows that gives you every feature this way.

> [!NOTE]
> wair-pods is an independent project. It is not made, affiliated with, sponsored, endorsed or supported by Apple Inc. Apple product and feature names are used only to describe compatibility.

<p align="center">
  <a href="https://github.com/Yurcek/wair-pods/releases/latest"><b>Download</b></a> |
  <a href="#features"><b>Features</b></a> |
  <a href="#before-you-install"><b>Before you install</b></a> |
  <a href="#install"><b>Install</b></a> |
  <a href="#uninstall"><b>Uninstall</b></a> |
  <a href="#help-and-feedback"><b>Help</b></a> |
  <a href="#credits-and-support"><b>Credits</b></a>
</p>

## Contents

- [Why wair-pods](#why-wair-pods)
- [Features](#features)
  - [Connection and battery](#connection-and-battery)
  - [Ear detection](#ear-detection)
  - [Noise control](#noise-control)
  - [Controls](#controls)
  - [Hearing and health](#hearing-and-health)
    - [Heart rate overlay](#heart-rate-overlay)
  - [Microphone](#microphone)
  - [Windows settings](#windows-settings)
  - [Mixer](#mixer)
  - [Hotkeys](#hotkeys)
  - [Tray and nearby popup](#tray-and-nearby-popup)
  - [First run](#first-run)
- [Supported AirPods](#supported-airpods)
- [Credits and support](#credits-and-support)
- [How wair-pods compares](#how-wair-pods-compares)
  - [wair-pods and wpods](#wair-pods-and-wpods)
- [Before you install](#before-you-install)
  - [Requirements](#requirements)
  - [Tested adapters](#tested-adapters)
  - [What Setup changes](#what-setup-changes)
  - [Upgrading from an older version that used Test Mode](#upgrading-from-an-older-version-that-used-test-mode)
- [Install](#install)
- [Uninstall](#uninstall)
- [Languages](#languages)
- [Help and feedback](#help-and-feedback)
  - [Reporting a problem](#reporting-a-problem)
- [Building from source](#building-from-source)
- [License and legal](#license-and-legal)

## Preview

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/home-top-dark.png"><img src="docs/screenshots/home-top-light.png" width="360" alt="wair-pods home screen"></picture></p>

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/popup-desktop-dark.png"><img src="docs/screenshots/popup-desktop-light.png" width="720" alt="wair-pods nearby popup in the corner of a Windows 11 desktop"></picture></p>
<p align="center"><i>The nearby popup on a Windows 11 desktop.</i></p>

<details>
<summary>See the full home screen</summary>
<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/home-dark.png"><img src="docs/screenshots/home-light.png" width="360" alt="wair-pods full home screen"></picture></p>
</details>

## Why wair-pods

- **Free and open source.** GPL-3.0, no drivers of its own. No trial, no subscription.
- **Stereo sound while the mic is on.** Your AirPods mic shows up in Windows as `Headset (A2DP, <AirPods name>)`, for example "Headset (A2DP, AirPods Pro)". Music and game audio stay stereo instead of dropping to the low-quality hands-free mode. Works on AirPods 4, AirPods 4 (ANC), AirPods 5, AirPods Pro 2 and Pro 3, and AirPods Max 2; older models send their mic only in hands-free mode (see [Supported AirPods](#supported-airpods)).
- **HD voice for older AirPods (experimental).** AirPods without the stereo mic get their mic through wair-pods, in the best voice codec the AirPods and your Bluetooth adapter manage, with mic modes and voice enhancement. Sound turns mono while an app uses the mic. Turn it on per pair in Windows settings.
- **Mic modes you can tune.** Standard, Voice Isolation and Wide Spectrum, each with a choice of noise-suppression models that run locally on your PC. Over a dozen models, plus Raw (no processing). Every model shows how heavy it is.
- **Voice enhancement.** Make your voice clearer and more even for calls.
- **Full AirPods controls.** Noise control with Adaptive, conversation awareness with an adjustable "Lower media to" level, Personalized Volume, Hearing Aid and Media Assist, heart rate on AirPods Pro 3, press speed, press-and-hold settings, tone volume and more.
- **Nearby popup, like on iPhone.** When your AirPods are near and connected to another device, wair-pods shows them with their battery. One click to connect. Works with several pairs.
- **Hotkeys that work anywhere.** Switch noise control and mic modes, connect or disconnect, or turn the mixer, low latency, Hearing Aid and more on and off, without leaving your game or call.
- **Mixer.** Hear your own mic or any other audio device in your AirPods, each at its own volume, on top of everything else.
- **Low latency for sound and mic** for games and calls. Each keeps its side awake: game sounds don't arrive late, and your voice comes through the moment you start talking.
- **Small, native and quick.** Written in Rust, with no .NET or WebView2 to install. One installer sets up wair-pods, its background service and usbip-win2. Works with Secure Boot on.
- **Clean, familiar design.** Grouped settings and controls in the style of the AirPods settings on iPhone, in Light, Dark or Auto theme. 45 languages.

## Features

Features show only when your AirPods model supports them. See [Supported AirPods](#supported-airpods).

### Connection and battery

- Connect, Disconnect and Reconnect from the Home screen. Connecting takes your AirPods over from another device, such as your phone.
- A battery ring under each bud and one under the case, with charging state, laid out as on the case card. AirPods Max show one battery value. You get a message when the battery is low.
- Several pairs of AirPods? Switch between them from the Home header.
- "Pair new AirPods" guide in 3 steps: open the lid, hold the back button until the light flashes white, choose them in Windows "Add a device".

### Ear detection

- See each AirPod's state: In ear, Out or In case.
- "Ear detection" pauses audio when you take an AirPod out (AirPods Max: when you take them off).

### Noise control

- Off, Transparency, Adaptive (on models that support it) and Noise Cancellation.
- Noise Cancellation and Adaptive need both AirPods in, unless you turn on "Noise cancellation with one AirPod".
- "Allow 'Off' in listening modes" adds Off to the modes you switch between by pressing and holding the stem (AirPods Max: the noise control button).

### Controls

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/controls-dark.png"><img src="docs/screenshots/controls-light.png" width="360" alt="wair-pods controls page"></picture></p>

- Double-press speed: Default, Slower or Slowest.
- Press-and-hold duration: Default, Shorter or Shortest.
- "Press and hold cycles through": pick at least 2 of Off, Transparency, Adaptive and Noise Cancellation.
- Tone volume for chimes like the connect sound.
- Conversation awareness "Lower media to" level, from 10% to 90%.

### Hearing and health

- **Conversation awareness** lowers your media and brings voices forward when you speak.
- **Personalized Volume** adjusts media volume to your surroundings.
- **Hearing Assistance** (AirPods Pro 2 and Pro 3): Hearing Aid, plus Media Assist for music, video and calls. Both use the hearing settings from your iPhone or iPad, so set those up there first. Hearing Aid works in Transparency. Media Assist for calls only works when the call uses Hands-Free mode.
- **Heart rate** (AirPods Pro 3) shows your BPM from the AirPods sensors. Not a medical device.

#### Heart rate overlay

<p align="center"><img src="docs/screenshots/heart-rate.png" width="480" alt="The heart rate overlay showing 72 BPM"></p>

On AirPods Pro 3, your pulse can stay on screen, above games and other apps. Clicks go through it. Turn it on in wair-pods' Windows settings page > Heart rate overlay.

- **Style and color:** heart and BPM or BPM only, in a fixed color or one that follows your pulse.
- **Size:** from 50% to 300%.
- **Position:** pick a corner, or turn on "Move on screen" and drag it anywhere, on any monitor. Turn it off when you're done, so clicks go through it again.

### Microphone

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mic-modes-dark.png"><img src="docs/screenshots/mic-modes-light.png" width="360" alt="wair-pods mic modes settings"></picture></p>

- Microphone side: Automatic, Always Left or Always Right.
- **Mic modes:** Standard, Voice Isolation and Wide Spectrum. Pick one on the Home screen. Turn modes on or off and choose the model for each mode in wair-pods' Windows settings page > Mic modes. Each model shows how heavy it is on your PC and how much delay it adds.
- **Voice enhancement:** Off, Apple-inspired, Clear voice auto level or Clear voice full-range level. Applies to every pair.

> [!NOTE]
> Mic modes are wair-pods' own processing, not Apple's. wair-pods runs open noise-suppression models on your PC and uses Apple's mode names for them.

<details>
<summary>All mic mode models</summary>

- **Standard:** GTCRN-vd 16k + HB gain (default), GTCRN 16k + HB passthrough.
- **Voice Isolation:** DPDFNet-8 48k (default), DPDFNet-8 48k 4 threads, DPDFNet-2 48k, NSNet2 48k, FastEnhancer-L/M/S/B/T 48k, DFN3 + residual filter.
- **Wide Spectrum:** WebRTC HPF + NS very high (default), Residual filter (Wiener), Raw (no processing).

</details>

### Windows settings

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/windows-settings-dark.png"><img src="docs/screenshots/windows-settings-light.png" width="360" alt="wair-pods Windows settings page"></picture></p>

For each pair (while connected):

- **Disable Hands-Free mode** keeps audio stereo. The mic comes through wair-pods instead. If you leave Hands-Free mode on, an app that uses the Hands-Free mic takes over the AirPods mic, and `Headset (A2DP, <AirPods name>)` goes quiet until that app stops using it. On AirPods without the stereo mic, Hands-Free mode stays on by default, as it is their only mic.
- **Low audio latency** keeps your AirPods' sound awake, so sounds play right away. It may use more battery.
- **Low mic latency** keeps the AirPods mic awake, so your mic is live the moment an app opens it. It shows when the mic comes through wair-pods. With HD voice, it keeps the voice link up, so sound stays mono the whole time. It may use more battery.
- **HD voice (experimental)**, for AirPods without the stereo mic: wair-pods takes over Hands-Free for the pair and brings its mic to `Headset (HD, <AirPods name>)` in the best voice codec the AirPods and your Bluetooth adapter manage (at least Windows' own Hands-Free quality), with mic modes and voice enhancement. Sound turns mono while an app uses the mic. Off by default.

For the app:

- Mic modes: turn modes on or off and pick a model for each.
- Mixer and Hotkeys (see below).
- [Heart rate overlay](#heart-rate-overlay): style, color, size and position.
- Start with Windows (opens in the tray when you sign in).
- Theme: Light, Dark or Auto (Auto follows Windows).
- Language.
- Use Windows accent color.

### Mixer

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/mixer-dark.png"><img src="docs/screenshots/mixer-light.png" width="360" alt="wair-pods mixer page"></picture></p>

- Hear your AirPods mic, another microphone or any other output in your AirPods, on top of Windows audio. Handy for checking how you sound, or for listening to a second device.
- Tick a device to add it and set its own volume.
- "Play ticked devices" turns them all off at once and keeps your picks for next time.

### Hotkeys

<details>
<summary>See the full hotkeys screen</summary>
<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/hotkeys-dark.png"><img src="docs/screenshots/hotkeys-light.png" width="360" alt="wair-pods hotkeys page"></picture></p>
</details>

- Set your own keys in wair-pods' Windows settings page > Hotkeys. They work in any app, even when wair-pods is in the tray.
- **Noise control:** next mode (the same modes as press and hold) or a key per mode. Press a mode's key again to go back to the mode you had before.
- **Mic mode:** next mode (the modes you turned on) or a key per mode.
- **Turn on / Turn off:** Mixer, Low audio latency, Low mic latency, Hands-Free mode, Conversation awareness, Hearing Aid and Media Assist. Give both the same key to switch with one press.
- **Connect / Disconnect:** connects your last used AirPods or disconnects the connected ones. Give both the same key to switch with one press.
- **Show or hide wair-pods.**
- Ready to use: **Win+Alt+N** switches noise control, **Win+Alt+V** switches mic modes and **Win+Alt+L** turns low mic latency on and off. Change or remove them any time.
- Click a key to change it, press Esc to cancel, and Backspace or the trash button to remove it. wair-pods warns you when two actions clash on one key, or when another app already uses it.
- A small notification shows each change. Mic modes and on/off switches also play a short sound. If you don't like it - turn the sounds off on the Hotkeys page.

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/notification-dark.png"><img src="docs/screenshots/notification-light.png" width="300" alt="wair-pods hotkey notification"></picture></p>

### Tray and nearby popup

- Closing the window keeps wair-pods in the tray. Tray menu: Open wair-pods, Start with Windows, Quit wair-pods.
- When your AirPods are near and connected to another device, a popup shows their picture, name and battery with Connect and Not now.
- Several pairs nearby? You get a "Connect AirPods?" list. Press Esc to dismiss.
- Nearby detection works after you connect your AirPods once.

### First run

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/first-run-dark.png?v=0.5.0"><img src="docs/screenshots/first-run-light.png?v=0.5.0" width="360" alt="wair-pods welcome screen"></picture></p>

On first launch, wair-pods shows a short welcome with the terms and a note that it isn't made by Apple. You can find the legal page in the app at any time.

## Supported AirPods

Supports AirPods (1st, 2nd and 3rd gen), AirPods 4 and 4 (ANC), AirPods 5, AirPods Pro (1st gen), Pro 2 and Pro 3, and AirPods Max (1st gen) and Max 2. Battery works on all of them. Other features depend on the model:

- "Noise cancellation with one AirPod" works on AirPods 4 (ANC), AirPods 5 and all AirPods Pro.
- "Allow 'Off' in listening modes" works on AirPods Pro 2 and AirPods Pro 3.
- Hearing Aid and Media Assist work on AirPods Pro 2 and AirPods Pro 3.
- AirPods (1st gen) and AirPods (2nd gen) also support the microphone side setting.
- AirPods Max use head detection.
- The stereo mic (`Headset (A2DP, <AirPods name>)`), mic modes and voice enhancement work on AirPods 4, AirPods 4 (ANC), AirPods 5, AirPods Pro 2, Pro 3 and AirPods Max 2. AirPods (1st, 2nd and 3rd gen), AirPods Pro (1st gen) and AirPods Max (1st gen) can't send their mic in stereo: it works through Windows' Hands-Free mode, or through wair-pods with HD voice (experimental), and sound turns mono while an app uses it.

## Credits and support

wair-pods is a modified version of [WPods](https://github.com/FPNDev/wpods) by fpndev (rimjoeh), released under the GPL-3.0. It keeps WPods' features and its way of handling Bluetooth and audio, rewritten in Rust with a new native interface, and adds the AirPods case popup, its own 3D device animations and its own identity. Fixes from WPods are still ported regularly.

Some fixes and features come from pull requests opened on WPods; each commit that ports one names it:

- [@nyakojiru](https://github.com/nyakojiru) - finishing the audio stream restart when the AirPods refuse it ([FPNDev/wpods#46](https://github.com/FPNDev/wpods/pull/46), first commit)
- [@Ahmed-Samir69](https://github.com/Ahmed-Samir69) - the heart-rate overlay ([FPNDev/wpods#49](https://github.com/FPNDev/wpods/pull/49))
- [@Leo9481](https://github.com/Leo9481) - no heart-rate thread after the session closes ([FPNDev/wpods#48](https://github.com/FPNDev/wpods/pull/48), item 24)
- [@inevolin](https://github.com/inevolin) - turning off usbip-win2's shutdown task that broke the adapter at startup ([FPNDev/wpods#6](https://github.com/FPNDev/wpods/pull/6))

If wair-pods is useful to you, you can support both projects on Ko-fi: [fpndev](https://ko-fi.com/fpndev), the original author, whose donations buy the test AirPods that make both apps better ([receipts](https://github.com/FPNDev/wpods/discussions/5)), and [Yurcek](https://ko-fi.com/yurcek), who makes wair-pods.

The 3D models behind the device animations are credited in [tools/device-renders/README.md](tools/device-renders/README.md).

## How wair-pods compares

There are other projects for AirPods on Windows and beyond. Here is how they line up.

| Feature                                    | wair-pods         | [wpods](https://github.com/FPNDev/wpods) (FPNDev) | [NTPods](https://github.com/arctumn/ntpods) (arctumn) | [NTPods](https://github.com/Ripthulhu/ntpods) (Ripthulhu fork) | [LibrePods](https://github.com/kavishdevar/librepods) | [MagicPods](https://magicpods.app/)  |
| ------------------------------------------ | ------------- | ------------------------------------------------- | ----------------------------------------------------- | -------------------------------------------------------------- | ----------------------------------------------------- | ------------------------------------ |
| Platforms                                  | Windows 10/11 | Windows 10/11                                     | Windows 10/11                                         | Windows 11                                                     | Android, Linux                                        | Windows (+ Linux via Steam)          |
| Price                                      | Free          | Free                                              | Free                                                  | Free                                                           | Free                                                  | Paid (trial)                         |
| Open source                                | Yes, GPL-3.0  | Yes, GPL-3.0                                      | Yes, GPL-3.0                                          | Yes, GPL-3.0                                                   | Yes, GPL-3.0                                          | No                                   |
| Needs Test Mode                            | **No**        | **No**                                            | Yes                                                   | Only for optional drivers                                      | No (Android: root on most devices)                    | Only for MagicAAP driver             |
| Battery incl. case                         | Yes           | Yes                                               | Yes                                                   | Yes                                                            | Yes                                                   | Yes                                  |
| Ear detection                              | Yes           | Yes                                               | Yes                                                   | Partial                                                        | Yes                                                   | Yes                                  |
| Noise control incl. Adaptive               | Yes           | Yes                                               | Yes                                                   | Yes                                                            | Yes                                                   | Yes (with MagicAAP)                  |
| Conversation awareness                     | Yes           | Yes                                               | Yes                                                   | Yes                                                            | Yes                                                   | Yes (with MagicAAP)                  |
| Personalized Volume                        | Yes           | Yes                                               | Yes                                                   | Yes                                                            | Yes (Android)                                         | Yes (with MagicAAP)                  |
| Hearing Aid                                | Yes\*         | Yes\*                                             | Experimental                                          | Experimental                                                   | Partial (Android, needs root)                         | No                                   |
| Heart rate                                 | Yes (Pro 3)   | Yes (Pro 3)                                       | Yes (Pro 3)                                           | Yes                                                            | Experimental (Android)                                | No                                   |
| Press-and-hold customization               | Yes           | Yes                                               | No                                                    | Yes                                                            | Yes (Android)                                         | Yes (with MagicAAP)                  |
| Stereo audio while mic is on               | Yes           | Yes                                               | Yes                                                   | Yes                                                            | Experimental                                          | No                                   |
| Mic noise-suppression modes (choose model) | Yes           | Yes                                               | No                                                    | No                                                             | No                                                    | No                                   |
| Voice enhancement                          | Yes           | Yes                                               | No                                                    | No                                                             | No                                                    | No                                   |
| Low-latency mode                           | Yes           | Yes                                               | No                                                    | Yes                                                            | No                                                    | Yes                                  |
| Nearby popup                               | Yes           | Yes                                               | Yes                                                   | Yes                                                            | Yes (Android)                                         | Yes                                  |
| Head gestures                              | No            | No                                                | No                                                    | No                                                             | Yes (Android)                                         | No                                   |
| Non-Apple earbuds                          | No            | No                                                | Partial (Beats)                                       | Partial (Powerbeats Pro 2)                                     | No                                                    | Yes (Beats, Galaxy Buds, Sony, more) |

\* Tested on AirPods Pro 2 only so far. Needs hearing set up on an iPhone or iPad first. wair-pods turns Hearing Aid and Media Assist on and off; it doesn't change the hearing settings themselves. Tried it on other AirPods? Please [open an issue](https://github.com/Yurcek/wair-pods/issues).

### wair-pods and wpods

wair-pods grew out of wpods, and the two share almost everything: the Bluetooth service, the AirPods features, the mic modes and the design. Fixes from wpods keep coming over. A few things are different in wair-pods:

- **A native app**, written in Rust with the [Rune](https://github.com/anomalyco/rune) interface toolkit (more below).
- **Limited mode on other adapters.** Some Bluetooth adapters aren't connected over USB, so the AirPods features can't use them. On those, wair-pods still shows the battery and the case popup, connects and disconnects, and runs the mixer and low audio latency. The features that need a USB adapter are hidden.
- **Heart rate overlay.** On AirPods Pro 3, your pulse can stay on screen, above games and other apps, at the size and place you choose.
- **3D animations** of each AirPods model on the home page and in the popup.

#### What Rust and Rune bring

wpods is a C# (.NET) app with a C++ helper, and its interface is a React web page shown in WebView2. wair-pods has the same parts, rebuilt in Rust:

- **No runtimes to install.** There's no .NET and no WebView2. Setup copies wair-pods, its service and usbip-win2, and that's all it needs.
- **The interface is drawn by the app itself.** Rune draws it on the GPU through wgpu (Direct3D 12) in the app's own process. There's no browser engine and no WebView2 processes beside it.
- **One language from the Bluetooth packets to the pixels.** The service, the AirPods protocol, the audio pipeline and the interface are all Rust. Nothing passes between a C# side and a TypeScript side as messages, and nothing crosses into a C++ helper. The interface is rebuilt from the same snapshot of the app's state, so it can't drift out of sync.
- **No garbage collector in the audio path.** The mic stream, the codecs' glue and the mixer run without GC pauses. The codecs and noise models themselves (FFmpeg, liblc3, RNNoise, DeepFilterNet, WebRTC) are the same native libraries in both apps.
- **Threads checked by the compiler.** The Bluetooth proxy, the AirPods session, the nearby scan and the audio each run on their own threads. Rust refuses to build code that shares data between them unsafely.
- **Tested without hardware.** Nearly 500 automated tests replay AirPods packets, Bluetooth traffic and connection sequences. Every page and popup can also be rendered to an image from the command line, which is how the screenshots here and the layouts in every language are checked.

#### Measured

<p align="center"><picture><source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/benchmark-dark.png"><img src="docs/screenshots/benchmark-light.png" width="720" alt="wair-pods against wpods: the window opens 56% faster, 29% less memory with the window open, 39% less in the background, 83% less for the Bluetooth service"></picture></p>

- **The window opens 56% faster.** It's on screen in 0.23 s instead of 0.53 s, and its content is drawn 40% sooner (0.47 s instead of 0.77 s).
- **29% less memory with the window open.** The app and its service take 82 MB, against 115 MB, in one process instead of seven.
- **39% less memory in the background.** In the tray, the app and its service take 20 MB, against 33 MB.
- **83% less memory for the Bluetooth service.** 3 MB instead of 17 MB.

Measured on 2026-12-15 on one Windows 11 PC (NVIDIA GPU), against wpods v0.4.5, with the AirPods paired but not connected. Each figure is the median of 5 launches, or of 3 minutes in the tray. Memory is what Task Manager shows, added up over every process of the app.

If you like how wpods does things, it's a great app too. Both are free and open source.

Based on each project's README, website and source code as of 2026-10-26 (wpods: v0.4.5, 2026-11-30). If something is wrong, please [open an issue](https://github.com/Yurcek/wair-pods/issues).

## Before you install

### Requirements

- Windows 10 (version 2004 or later) or Windows 11, x64.
- Administrator rights to install.
- A Bluetooth adapter connected over USB, built in or a dongle, for every feature. With other adapters wair-pods runs in limited mode: battery, case popup, connecting, mixer and low audio latency.

### Tested adapters

- **Intel Wi-Fi 6E AX211** (USB ID 8087:0033) - AirPods Pro 2 & 3 - tested by the maintainer
- **Intel Wireless-AC 9460/9560** (USB ID 8087:0AAA) - AirPods Pro 2 - tested by [@KarlTaok](https://github.com/KarlTaok) ([report](https://github.com/FPNDev/wpods/issues/2))
- **MediaTek RZ616 (MT7922)** (USB ID 0E8D:0616) - AirPods Pro 3 - tested by [@marcoturi](https://github.com/marcoturi) ([report](https://github.com/FPNDev/wpods/issues/9))

Thanks to everyone who provided adapter reports!

Other AirPods models and other Bluetooth adapters (Realtek, Qualcomm, Broadcom and others) are supported but haven't been tested yet. On some PCs the Bluetooth adapter is one part of a combined USB device, like the MediaTek RZ616 above. wair-pods supports these too.

**Your adapter helps everyone.** Every Bluetooth adapter is a little different, so please tell us how wair-pods works with yours, even if everything just works: [send an adapter report](https://github.com/Yurcek/wair-pods/issues/new?template=adapter_report.yml). It takes two minutes and shows the next person that their adapter is safe to use.

### What Setup changes

- **Your Bluetooth adapter:** wair-pods' background service takes it over with WinUSB (built into Windows) and hands it back to Windows as a virtual adapter. Your Bluetooth devices keep working.
- **usbip-win2:** Setup silently installs these Microsoft-signed USB/IP drivers by Vadym Hrynchyshyn (BSD 2-Clause). They provide the virtual Bluetooth adapter and the wair-pods mic.
- **Reversible:** the adapter goes back to Windows' own driver when you uninstall wair-pods, and on its own if the takeover fails 3 times in 10 minutes.
- You do this at your own risk. wair-pods comes with no warranty.

### Upgrading from an older version that used Test Mode

Older versions of WPods needed Windows Test Mode and Secure Boot off. This version needs neither. Setup offers to turn Test Mode off and suggests turning Secure Boot back on. Have your BitLocker recovery key ready: Windows may ask for it after these changes.

## Install

1. **Download** `wair-pods-Setup.exe` from the [latest release](https://github.com/Yurcek/wair-pods/releases/latest).
2. **Run it.** Read and accept the terms. They explain the Bluetooth adapter takeover.
3. **Choose your options:**
   - Create a desktop shortcut (off by default).
   - Start wair-pods when I sign in (on by default).
   - Keep wair-pods up to date automatically (on by default).
4. Setup installs wair-pods, its background service and usbip-win2. Restart if Setup asks you to.
5. **Open wair-pods** and accept the terms on the welcome screen. Open your AirPods case near your PC (AirPods Max: take them out of the Smart Case) and click **Connect**. Not paired yet? Use "Pair new AirPods" or "Open Bluetooth settings".

If the install fails, run Setup again.

**Updating:** wair-pods keeps itself up to date. It checks for new versions, downloads them in the background and installs them the next time wair-pods starts. To update right away, click **Update now** when wair-pods shows a new version. You can turn automatic updates off in wair-pods' Windows settings page. Running a newer Setup by hand works too and keeps your choices.

## Uninstall

1. Open Windows **Settings > Apps > Installed apps**, find **wair-pods** and choose **Uninstall**.
2. Choose whether to also remove your wair-pods settings (No by default). It then gives your Bluetooth adapter back to Windows' own driver and removes wair-pods and the startup entry.

## Languages

wair-pods speaks 45 languages:

Arabic, Bangla, Bulgarian, Catalan, Chinese (Simplified; Traditional, Taiwan; Traditional, Hong Kong), Croatian, Czech, Danish, Dutch, English (US, UK, Australia, India), Finnish, French (France, Canada), German, Greek, Gujarati, Hebrew, Hindi, Hungarian, Indonesian, Italian, Japanese, Kannada, Kazakh, Korean, Lithuanian, Malay, Malayalam, Marathi, Norwegian Bokmal, Odia, Polish, Portuguese (Brazil, Portugal), Punjabi, Romanian, Slovak, Slovenian, Spanish (Spain, Latin America, US), Swedish, Tamil, Telugu, Thai, Turkish, Ukrainian, Urdu and Vietnamese.

Arabic, Hebrew and Urdu use a right-to-left layout. Translations other than English and Ukrainian were made with AI help and have not been reviewed by native speakers yet. Spotted something off? Please [open an issue](https://github.com/Yurcek/wair-pods/issues).

Choose "Same as Windows" or pick a language in wair-pods' Windows settings page. It switches right away.

## Help and feedback

Found a bug, have an idea, or something doesn't work with your AirPods? Please [open an issue](https://github.com/Yurcek/wair-pods/issues/new/choose).

### Reporting a problem

The issue form asks for a few details. They help us find the cause much faster, especially your Bluetooth adapter and the wair-pods logs.

<details>
<summary>How do I find my Bluetooth adapter?</summary>

1. Right-click the Start button and choose **Device Manager**.
2. Expand **Bluetooth**. Your adapter is the entry with a name like "Intel(R) Wireless Bluetooth(R)", "Realtek Bluetooth Adapter" or "MediaTek Bluetooth Adapter" (not your headphones or other devices).
3. Right-click it > **Properties** > **Details** tab > choose **Hardware Ids**. Copy the first line, for example `USB\VID_8087&PID_0033&REV_0000`.

Put the name and that line in your report.

</details>

<details>
<summary>How do I get the wair-pods logs?</summary>

wair-pods keeps two logs:

- The background service: `C:\ProgramData\wair-pods\logs`
- The app: `%LOCALAPPDATA%\wair-pods\logs` (paste this into the File Explorer address bar)

Right-click each `logs` folder > **Compress to ZIP file**, then drag both zips into the issue. If they are bigger than 25 MB, upload them to OneDrive, Google Drive or similar and paste the link.

The logs contain the names and Bluetooth addresses of your devices. They never contain pairing keys, audio, or anything you type.

</details>

<details>
<summary>Which Windows version do I have?</summary>

Press **Win+R**, type `winver` and press Enter. Copy the version and build, for example "Version 24H2 (OS Build 26100.2605)".

</details>

<details>
<summary>Which wair-pods version do I have?</summary>

Open wair-pods' Windows settings page. The version is shown under **Updates**.

</details>

## Building from source

wair-pods is a Rust workspace: `crates/wair-app` (the app, with the [Rune](https://github.com/anomalyco/rune) UI), `crates/wair-service` (the background service), `crates/wair-core`, `crates/wair-audio`, `crates/wair-win` and `crates/wair-ipc`.

- Rust (stable, MSVC toolchain) and the Windows SDK (for the icon and version resources).
- `cargo build` builds both programs; `cargo test` runs the tests. The native libraries the mic uses (FFmpeg, ONNX Runtime, the noise-suppression models) are built by `native\*.ps1` into `.build\native\bin`.
- `.\build.ps1` builds everything and packs `dist\wair-pods-Setup.exe` with Inno Setup 6.

## License and legal

wair-pods is free software under the GPL-3.0 license. See [LICENSE](LICENSE). Third-party components and their licenses are listed in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).
wair-pods is not made, affiliated with, sponsored, endorsed or supported by Apple Inc.

Apple, AirPods, AirPods Pro, AirPods Max, iPhone, iPad and Mac are trademarks of Apple Inc., registered in the U.S. and other countries. Feature names (Noise Cancellation, Transparency, Adaptive, Conversation Awareness, Personalized Volume, Hearing Assistance, Hearing Aid, Media Assist, Standard, Voice Isolation, Wide Spectrum) are Apple's names, used only to describe compatibility.

wair-pods is provided as is, without warranty of any kind. Heart rate is not a medical device and is not for medical use.
