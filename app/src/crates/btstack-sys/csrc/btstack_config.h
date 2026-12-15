/*
 * btstack_config.h - BTstack compile-time configuration for BlueCaster v2
 *
 * Classic Bluetooth A2DP Source + AVRCP with vendor codecs over a host-side
 * HCI transport (WinUSB via nusb, or H4 over TCP to tools/emu), plus LE
 * central / ISO for the experimental LE Audio (bt-host's le module).
 *
 * Same values as v1 (app/src/btstack_config.h at b819893). LE is compiled in
 * always but stays inert unless LE Audio is enabled: by default the HCI
 * transport hides the controller's LE support from BTstack (btstack-sys
 * src/transport.rs, "LE hidden"), so HCI init sends the commands of a build
 * without LE, and SM, the ATT server and the GATT client are only set up
 * when LE Audio is on (Stack::le_init).
 *
 * SPDX-License-Identifier: Apache-2.0 OR MIT
 */

#ifndef BTSTACK_CONFIG_H
#define BTSTACK_CONFIG_H

/* Platform features */
#define HAVE_ASSERT
#define HAVE_MALLOC
#define HAVE_POSIX_FILE_IO   /* chipset drivers read firmware files */
#define HAVE_POSIX_TIME

/* Classic Bluetooth (required for A2DP) */
#define ENABLE_CLASSIC

/* Security: Simple Secure Pairing (SSP) for headphone pairing */
#define ENABLE_SOFTWARE_AES128

/* Logging (to the HCI dump: BlueCaster routes it to tracing) */
#define ENABLE_LOG_ERROR
#define ENABLE_LOG_INFO

/* L2CAP Enhanced Retransmission (some A2DP devices use this) */
#define ENABLE_L2CAP_ENHANCED_RETRANSMISSION_MODE

/* HCI ACL buffer size - large enough for A2DP media packets */
#define HCI_ACL_PAYLOAD_SIZE (1691 + 4)
#define HCI_INCOMING_PRE_BUFFER_SIZE 14

/* HFP audio (headset microphone, developer mode): SCO data over HCI (the H4
 * transport, or USB isochronous on interface 1), mSBC and LC3-SWB. The codecs
 * are offered only by the voice AG (Stack::hfp_ag_init(true)), and USB is an
 * H2 transport only then. NOT inert at HCI init: ENABLE_SCO_OVER_HCI makes
 * hci.c send Write Synchronous Flow Control Enable and Write Default
 * Erroneous Data Reporting to every controller listing them; without voice
 * the transport clears those supported-commands bits (Stack::set_sco_hidden,
 * crate::transport), so only Broadcom controllers still get the extra
 * vendor command (BCM Write SCO PCM Int: SCO routed over HCI). */
#define ENABLE_SCO_OVER_HCI
#define ENABLE_HFP_WIDE_BAND_SPEECH
#define ENABLE_HFP_SUPER_WIDE_BAND_SPEECH

/* Link key storage for paired devices */
#define NVM_NUM_LINK_KEYS          16

/* LE bonds (le_device_db_tlv.c). One device takes one, an earbud pair two,
 * and so does each classic device that gave its LE keys (src/ctkd.rs); the
 * oldest goes when all are taken (src/le_bonds.rs). A bond costs a byte here,
 * 68 bytes of the bonds file, and an AES block per private address that is
 * looked up. At most 66: bond 66 would have the TLV tag of att_server's
 * Database Hash ('BTD' + 'B'). */
#define NVM_NUM_DEVICE_DB_ENTRIES  64
#if NVM_NUM_DEVICE_DB_ENTRIES > 66
#error "LE bond 66 has the TLV tag of the GATT Database Hash"
#endif

/* LE (experimental LE Audio). Compiled in always, but inert unless LE Audio
 * is enabled: only then is the controller's LE support visible to BTstack
 * and are SM, the ATT server and the GATT client initialized. BlueCaster acts as
 * LE central and advertises only while it broadcasts (Auracast source,
 * developer mode: extended + periodic advertising and a BIG);
 * ENABLE_LE_PERIPHERAL is needed by BTstack's extended advertising code. */
#define ENABLE_BLE
#define ENABLE_LE_CENTRAL
#define ENABLE_LE_PERIPHERAL
#define ENABLE_LE_SECURE_CONNECTIONS
#define ENABLE_MICRO_ECC_P256              /* software P-256 (3rd-party/micro-ecc) */
#define ENABLE_LE_DATA_LENGTH_EXTENSION
/* LE credit based channels: the audio of ASHA hearing aids (bt-host's
 * le/asha.rs opens one per hearing aid; nothing listens for incoming ones) */
#define ENABLE_L2CAP_LE_CREDIT_BASED_FLOW_CONTROL_MODE
#define ENABLE_LE_EXTENDED_ADVERTISING     /* extended scanning when the controller has it */
#define ENABLE_LE_ISOCHRONOUS_STREAMS      /* CIG / CIS as central, BIG, HCI ISO data */
#define ENABLE_LE_PERIODIC_ADVERTISING     /* the BASE of a broadcast (Auracast source) */

/* Keyboards and mice (issue #413) that advertise with resolvable private
 * addresses: BTstack fills the controller's resolving list with the IRKs of
 * the LE bonds and turns address resolution on, so the background
 * connection's accept list matches their identity addresses. Inert in every
 * other run: the transport hides LE Set Address Resolution Enable from
 * BTstack (btstack-sys src/transport.rs, "Address resolution hidden"), and
 * hci.c touches the resolving list only when the controller lists it. */
#define ENABLE_LE_PRIVACY_ADDRESS_RESOLUTION

/* ATT server: a read / write callback may answer "pending". btstack-sys does
 * so only while the application is busy (an ATT request processed from
 * within one of its own calls) and lets BTstack ask again right after. */
#define ENABLE_ATT_DELAYED_RESPONSE

/* LE Audio limits: CIS per CIG (N devices x M sink ASEs) and the ISO SDU
 * reassembly size (2 channels x 155 octets of LC3 48_6, plus headroom) */
#define MAX_NR_CIS                 4
#define HCI_ISO_PAYLOAD_SIZE       400

/* Broadcast (Auracast source): BIS per BIG (layout single: FL FR RL RR) */
#define MAX_NR_BIS                 4

/* CCC values of bonded GATT clients att_server keeps in the bond TLV, for
 * all clients together (default 20; the oldest go first, and that client is
 * not notified again until it writes them anew). The PC's GATT server has 23
 * CCCs (Service Changed, GMCS 10, GTBS 12): room for all of them of every
 * bond. The TLV tags are bluecaster_ccc_tag (shim.c), at most 2560. */
#define BLUECASTER_GATT_SERVER_CCCS  23
#define NVN_NUM_GATT_SERVER_CCC    (NVM_NUM_DEVICE_DB_ENTRIES * BLUECASTER_GATT_SERVER_CCCS)
#if NVN_NUM_GATT_SERVER_CCC > 2560
#error "bluecaster_ccc_tag has no tags for this many CCC values"
#endif

/* A2DP explicit config: disable SBC auto-selection, allow vendor codec config.
 * Required for LDAC/aptX - BTstack's auto-mode only handles SBC. */
#define ENABLE_A2DP_EXPLICIT_CONFIG

/* A2DP: 12 source stream endpoints (LDAC, aptX HD, aptX, aptX LL, SBC (also SBC XQ), AAC, LHDC V5, FastStream,
 * Opus, Opus 05, aptX Adaptive, SSC), and the A2DP sink tool's (developer mode, only while it is on) for every
 * codec BlueCaster decodes: SBC, AAC, aptX, aptX HD, aptX LL, FastStream, Opus, Opus 05, SSC.
 * More headphones (developer mode): another 12 source endpoints for each further headphone
 * (bt-host outputs.rs, at most 3), created at its first use and listed only while it uses one.
 * 21 + 3 * 12 = 57 SEIDs, within AVDTP's 62.
 * The pool is static: an endpoint beyond this count fails to register. */
#define MAX_NR_AVDTP_STREAM_ENDPOINTS  57
/* AVDTP connections: a stream to headphones; beside it, the A2DP sink tool's
 * from a phone (developer mode); and up to 3 further headphones (developer
 * mode), each opened by BlueCaster. Without the tool a device can open an
 * AVDTP connection of its own only while none is open: taken as before. */
#define MAX_NR_AVDTP_CONNECTIONS       5
/* Not read by BTstack (one A2DP source connection per AVDTP connection):
 * the stream's headphones and 3 further ones */
#define MAX_NR_A2DP_SOURCE_CONNECTIONS 4

#endif /* BTSTACK_CONFIG_H */
