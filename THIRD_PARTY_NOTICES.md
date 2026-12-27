# Third-Party Notices, Licenses, Patents & Trademarks

This document lists every third-party library and external component actually compiled into, linked with, or optionally downloaded by **BlueCaster Hi-Fi** (`bluecaster-core.exe` and `bluecaster-driver.exe`), a lean Windows user-mode Bluetooth audio fork of [BlueCaster](https://github.com/SeiyaFunaokaJP/BlueCaster).

> **Lean Build Pruning Note:** Compared to upstream BlueCaster, the following third-party codecs and desktop UI stacks are **excluded** from the Cargo workspace (`Cargo.toml` `exclude`), are **not** compiled, and are **not** linked into the binaries: `libopenaptx`, `lhdcv5-enc`, `opus`, `ssc-enc`, `aptx-adaptive`, GPUI (`gpui`), Fluent / Lucide icons, and `sign-update`. Only the active dependencies documented below are present in this build.

---

## Active Bundled / Linked Component Summary

| Component | Version / Pinned Commit | License / Terms | Linked Into | Special Disclosures |
|---|---|---|---|---|
| **BlueCaster** (upstream base) | `2026` | `Apache-2.0 OR MIT` | Both binaries | Upstream copyright preserved (`Seiya Funaoka`) |
| **BTstack** (`extern/btstack`) | `v1.8.3-39-g9edb5d82e` (`9edb5d82`) | `LicenseRef-BTstack` (BSD-3-Clause + Clause 4) | `bluecaster-core.exe` | **Personal / non-commercial use only**; commercial license required from BlueKitchen GmbH |
| **libldac** (`extern/libldac`) | `android-15.0.0_r36-4-geeee1a3` (`eeee1a3f`) | `Apache-2.0` + `NOTICE` | `bluecaster-core.exe` | AOSP encoder; Sony LDAC certification notice preserved verbatim |
| **Fraunhofer FDK-AAC** (`extern/fdk-aac`) | `v3.0.0` (`a68a51aa`) | `FDK-AAC` Software License | `bluecaster-core.exe` | **NO PATENT LICENSE** (§3); **GPL-incompatible**; free source availability obligation (§2) |
| **Bluedroid SBC** (Rust port + C helper) | AOSP Bluedroid | `Apache-2.0` | `bluecaster-core.exe` | Safe Rust port in `codec/src/sbc/` + BTstack `3rd-party/bluedroid` |
| **micro-ecc** (`btstack/3rd-party/micro-ecc`) | Bundled with BTstack | `BSD-2-Clause` | `bluecaster-core.exe` | ECDH P-256 for Bluetooth LE Secure Connections |
| **rijndael** (`btstack/3rd-party/rijndael`) | Bundled with BTstack | Public Domain | `bluecaster-core.exe` | AES-128 block cipher for BTstack SMP |
| **tinydir** (`btstack/3rd-party/tinydir`) | Bundled with BTstack | `BSD-2-Clause` | `bluecaster-core.exe` | Directory traversal in BTstack Windows TLV |
| **liblc3 / lc3-google** (`btstack/3rd-party/lc3-google`) | Bundled with BTstack | `Apache-2.0` | Optional crate (`lc3-sys`) | Built as workspace crate; Classic A2DP build does not stream LE Audio |
| **nusb** (vendored patch `app/src/crates/nusb`) | `0.2.8` | `MIT OR Apache-2.0` | `bluecaster-core.exe` | Local WinUSB handle access patch |
| **Rust Crates** (`Cargo.lock`) | Pinned in `Cargo.lock` | `MIT` / `Apache-2.0` / `BSD` / `ISC` / `Zlib` / `Unicode-3.0` | Both binaries | Permissive open-source crates only |
| **VB-CABLE** *(External, Not Bundled)* | `VBCABLE_Driver_Pack46.zip` | VB-Audio Donationware | **Never bundled** | Downloaded on-demand by setup script with SHA-256 verification |

---

## 1. Upstream Project Attribution — BlueCaster

- **Upstream Repository:** <https://github.com/SeiyaFunaokaJP/BlueCaster>
- **Copyright:** `Copyright (c) 2026 Seiya Funaoka`
- **License:** Dual-licensed under `Apache-2.0 OR MIT` (see `LICENSE`, `LICENSE-APACHE`, `LICENSE-MIT`).
- **Scope:** Core Windows user-mode Bluetooth audio architecture, WinUSB driver lifecycle base, BTstack FFI bindings, WASAPI capture crate, and safe Rust Bluedroid SBC port.

---

## 2. BTstack (BlueKitchen GmbH)

- **Source:** <https://github.com/bluekitchen/btstack>
- **Pinned Commit:** `9edb5d82ea6ec4466a393415d65030929330acdf` (`v1.8.3-39-g9edb5d82e`)
- **Path:** `extern/btstack/` (compiled unmodified by `app/src/crates/btstack-sys/build.rs`)
- **Copyright:** `Copyright (C) 2009 BlueKitchen GmbH. All rights reserved.`
- **License:** Custom BSD-3-Clause-style license with **Non-Commercial Clause 4** (`LicenseRef-BTstack`).

### Critical License Restriction (Non-Commercial Only)

> **Clause 4 of the BTstack License:**
> *"Any redistribution, use, or modification is done solely for personal benefit and not for any commercial purpose or for monetary gain."*

- Personal, educational, and non-commercial use and redistribution of source and binaries are permitted subject to retaining the BTstack copyright notice and license terms.
- **Commercial use or monetary redistribution is prohibited** without a separate commercial license from BlueKitchen GmbH (<mailto:contact@bluekitchen-gmbh.com>).
- Because BTstack is statically linked into `bluecaster-core.exe`, this non-commercial restriction applies to distributed binaries regardless of the permissive `Apache-2.0 OR MIT` license of the Rust source code.

### Verbatim BTstack License (`extern/btstack/LICENSE`)

```text
Copyright (C) 2009 BlueKitchen GmbH
All rights reserved

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

3. Neither the name of the copyright holders nor the names of
   contributors may be used to endorse or promote products derived
   from this software without specific prior written permission.

4. Any redistribution, use, or modification is done solely for
   personal benefit and not for any commercial purpose or for
   monetary gain.

THIS SOFTWARE IS PROVIDED BY BLUEKITCHEN GMBH AND CONTRIBUTORS
``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS
FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL BLUEKITCHEN
GMBH OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS
OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED
AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF
THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF
SUCH DAMAGE.

Please inquire about commercial licensing options at
contact@bluekitchen-gmbh.com
```

---

## 3. libldac (AOSP LDAC Encoder Library)

- **Source:** <https://android.googlesource.com/platform/external/libldac>
- **Pinned Commit:** `eeee1a3f5f8df1282e3a6d297085885fd886737b` (`android-15.0.0_r36-4-geeee1a3`)
- **Path:** `extern/libldac/` (compiled via `app/src/crates/ldac-sys/build.rs`)
- **Copyright:** `Copyright (C) 2013 - 2016 Sony Corporation`
- **License:** `Apache-2.0` (`LICENSE-APACHE`)

### Verbatim `NOTICE` (`extern/libldac/NOTICE`)

```text
---------------
 Certification
---------------
   Taking the certification process is required to use LDAC in your products.
   For the detail of certification process, see the following URL:
      https://www.sony.net/Products/LDAC/aosp/
```

This independent open-source software project is **not** LDAC-certified by Sony Group Corporation.

---

## 4. Fraunhofer FDK AAC Codec Library (`fdk-aac`)

- **Source:** <https://github.com/mstorsjo/fdk-aac>
- **Pinned Commit:** `a68a51aa45d86a43c7b228e3d45624af09dcdd8d` (`v3.0.0`)
- **Path:** `extern/fdk-aac/` (compiled unmodified via `app/src/crates/fdkaac-sys/build.rs`)
- **Copyright:** `© Copyright 1995 - 2018 Fraunhofer-Gesellschaft zur Förderung der angewandten Forschung e.V.`
- **License:** Software License for The Fraunhofer FDK AAC Codec Library for Android (`SPDX: FDK-AAC`, full text in `extern/fdk-aac/NOTICE`).

### Mandatory Disclosures

1. **NO PATENT LICENSE (Section 3):** The FDK-AAC software license grants copyright permission only and explicitly grants **no express or implied license to any patent claims** (including Fraunhofer's or Via Licensing's AAC patent pool). Users and redistributors are solely responsible for ensuring they hold any patent licenses required in their jurisdiction before using or distributing AAC encoding functionality.
2. **GPL Incompatibility:** Because Section 2 ("no copyright license fees may be charged") and Section 3 ("only for purposes that are authorized by appropriate patent licenses") impose restrictions beyond the GNU GPL, **fdk-aac is incompatible with the GNU General Public License (GPLv2 / GPLv3)**. This project does not link any GPL-licensed code.
3. **Source Availability Obligation (Section 2):** Binary redistributions must retain the complete text of `extern/fdk-aac/NOTICE` and make the complete source code of `fdk-aac` available free of charge (satisfied via the pinned submodule at commit `a68a51aa45d86a43c7b228e3d45624af09dcdd8d`).
4. **No Endorsement:** The name of Fraunhofer may not be used to endorse or promote products derived from this software without prior written permission.

---

## 5. Bluedroid SBC (AOSP)

- **Rust Port (`app/src/crates/codec/src/sbc/`):** Bit-exact safe Rust port of Bluedroid's fixed-point SBC encoder used for `SBC` and `SBC-XQ` Dual-Channel streaming.
- **C Helper (`extern/btstack/3rd-party/bluedroid/`):** Bluedroid SBC encoder/decoder compiled by `btstack-sys`.
- **Copyright:** `Copyright (C) 1999-2012 Broadcom Corporation`
- **License:** `Apache-2.0` (`LICENSE-APACHE`)

---

## 6. Subcomponents Bundled Inside `extern/btstack/3rd-party/`

| Component | Path | Copyright | License |
|---|---|---|---|
| **micro-ecc** | `extern/btstack/3rd-party/micro-ecc` | `Copyright (c) 2014, Kenneth MacKay` | `BSD-2-Clause` |
| **tinydir** | `extern/btstack/3rd-party/tinydir` | `Copyright (c) 2013-2019, Cong Xu` | `BSD-2-Clause` |
| **rijndael** | `extern/btstack/3rd-party/rijndael` | `Vincent Rijmen, Antoon Bosselaers, Paulo Barreto` | Public Domain |
| **lc3-google** (`liblc3`) | `extern/btstack/3rd-party/lc3-google` | `Copyright 2022 Google LLC` | `Apache-2.0` |

---

## 7. VB-Audio Virtual Cable (`VB-CABLE`) — NOT BUNDLED

- **Vendor:** VB-Audio Software (<https://vb-audio.com/Cable/>)
- **License:** Proprietary Donationware (free for personal use; commercial redistribution prohibited without VB-Audio authorization).
- **Handling in This Project:** **Zero VB-Audio files, drivers, or binaries are stored in this repository or bundled in releases.** When the user chooses to configure an isolated virtual headphone playback endpoint, `scripts/Install-VirtualAudioEndpoint.ps1` (or `bluecaster-core.exe --ldac-setup-virtual-audio`) downloads `VBCABLE_Driver_Pack46.zip` directly from VB-Audio's official download mirror and verifies its exact SHA-256 digest (`bc44e8974191a5a2427d6c979e2dab08dbb09925f3f435dfa2f0ba3e45b6eb90`) before invoking the official signed Microsoft-attested installer.

---

## 8. Rust Workspace Dependencies (`Cargo.lock`)

All Rust crate dependencies resolved in `Cargo.lock` (including `windows`, `tokio`, `serde`, `serde_json`, `rtrb`, `nusb`, `tray-icon`, `tao`, `ureq`, `rustls`, `sha2`, `tracing`, `thiserror`, `flate2`, `crc32fast`) use permissive OSI-approved licenses (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`). No `GPL` or `AGPL` crates are linked into the workspace.

---

## 9. Firmware, Trademark & Non-Affiliation Disclaimers

This software may read firmware from vendor Bluetooth drivers already installed on your PC, or download Realtek firmware from the `linux-firmware` project, to initialize your own adapter. No firmware is distributed with this project. Vendor license terms apply.

Intel, Logitech, Qualcomm, aptX, MediaTek, Realtek, Broadcom, Microsoft, Sony, LDAC, Bluetooth, Japan Audio Society marks, and all product names belong to their respective owners and are used only to describe compatibility. No endorsement is implied.

- **LDAC** and the **LDAC** logo are trademarks of **Sony Group Corporation**.
- **Bluetooth** and the Bluetooth word mark/logos are registered trademarks owned by **Bluetooth SIG, Inc.**
- **Fraunhofer** and **FDK AAC** are trademarks or names associated with **Fraunhofer-Gesellschaft zur Förderung der angewandten Forschung e.V.**
- **Windows**, **WinUSB**, and **WASAPI** are trademarks of **Microsoft Corporation**.
- **VB-CABLE** and **VB-Audio** are trademarks of **VB-Audio Software**.
- All other product names, headphone models, and hardware trademarks mentioned in compatibility notes are the property of their respective owners and are used strictly for descriptive identification.

**Non-Affiliation:** This repository is an independent open-source systems engineering project. It is **not** certified by, affiliated with, endorsed by, or sponsored by Sony Group Corporation, Bluetooth SIG, Inc., Fraunhofer-Gesellschaft, Intel Corporation, Microsoft Corporation, or VB-Audio Software.
