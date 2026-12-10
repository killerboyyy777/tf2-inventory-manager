//! Exact GC wire formats for item actions.
//!
//! Sources: ValveSoftware/source-sdk-2013 `econ_gcmessages.h` / `econ_gcmessages.proto`
//! and the GameTracking-TF2 / node-tf2 protobufs. Protobuf messages are framed with
//! `type | 0x80000000`, a zero-length protobuf header, then the encoded body; legacy
//! structs get the 18-byte standard header. Nothing here touches the network: the
//! caller hands the finished packet to `Bridge::send_raw`.

use crate::actions::Action;
use crate::gc::PROTO_MASK;
use crate::proto::{
    CMsgApplyAutograph, CMsgApplyStrangeCountTransfer, CMsgApplyStrangePart, CMsgApplyToolToItem,
    CMsgApplyUpgradeCard, CMsgConsumePaintkit, CMsgCraftCollectionUpgrade, CMsgGCCollectItem,
    CMsgGCRemoveCustomizationAttributeSimple, CMsgGCRemoveStrangePart, CMsgGCRemoveUpgradeCard,
    CMsgResetStrangeScores, CMsgSetItemPositions, CMsgSortItems, CMsgUseItem, ItemPosition,
};
use crate::gc::Bridge;
use anyhow::Result;
use prost::Message;

pub const EGC_SET_ITEM_POSITIONS: u32 = 1100;
pub const EGC_CRAFT: u32 = 1002;
pub const EGC_CRAFT_RESPONSE: u32 = 1003;
pub const EGC_DELETE: u32 = 1004;
pub const EGC_NAME_ITEM: u32 = 1006;
pub const EGC_UNLOCK_CRATE: u32 = 1007;
pub const EGC_UNLOCK_CRATE_RESPONSE: u32 = 1008;
pub const EGC_PAINT_ITEM: u32 = 1009;
pub const EGC_PAINT_ITEM_RESPONSE: u32 = 1010;
pub const EGC_SET_STYLE: u32 = 1039;
pub const EGC_REMOVE_ITEM_NAME: u32 = 1030;
pub const EGC_GIFT_WRAP: u32 = 1032;
pub const EGC_GIFT_WRAP_RESPONSE: u32 = 1033;
pub const EGC_DELIVER_GIFT: u32 = 1034;
pub const EGC_DELIVER_GIFT_GIVER: u32 = 1098;
pub const EGC_UNWRAP_GIFT: u32 = 1037;
pub const EGC_UNWRAP_GIFT_RESPONSE: u32 = 1038;
pub const EGC_USE_ITEM: u32 = 1025;
pub const EGC_USE_ITEM_RESPONSE: u32 = 1026;
pub const EGC_SORT_ITEMS: u32 = 1041;
pub const EGC_BACKPACK_SORT_FINISHED: u32 = 1058;
pub const EGC_APPLY_STRANGE_PART: u32 = 1070;
pub const EGC_REMOVE_STRANGE_PART: u32 = 1073;
pub const EGC_RESET_STRANGE_SCORES: u32 = 1074;
pub const EGC_APPLY_UPGRADE_CARD: u32 = 1077;
pub const EGC_REMOVE_UPGRADE_CARD: u32 = 1078;
pub const EGC_APPLY_XIFIER: u32 = 1082;
pub const EGC_APPLY_XIFIER_RESPONSE: u32 = 1083;
pub const EGC_APPLY_AUTOGRAPH: u32 = 2523;
pub const EGC_STRANGE_COUNT_TRANSFER: u32 = 2566;
pub const EGC_TRADE_UP: u32 = 2567;
pub const EGC_CONSUME_PAINT_KIT: u32 = 6565;

/// Keyless cases use this as the tool ID (Valve's `OpenKeylessCase`).
pub const INVALID_ITEM_ID: u64 = u64::MAX;

/// `k_EGCMsgResponseOK` and the UseItem codes that mean "the item was consumed".
pub const USE_ITEM_OK: &[u32] = &[0, 4];

fn u64le(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}
fn u32le(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}
fn i16le(v: i16) -> [u8; 2] {
    v.to_le_bytes()
}
fn u16le(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}

/// Wrap an encoded protobuf body the way `ISteamGameCoordinator` expects it.
fn proto<T: Message>(msg_type: u32, msg: &T) -> (u32, Vec<u8>) {
    let body = msg.encode_to_vec();
    let mut payload = Vec::with_capacity(8 + body.len());
    payload.extend_from_slice(&u32le(msg_type | PROTO_MASK));
    payload.extend_from_slice(&u32le(0));
    payload.extend_from_slice(&body);
    (msg_type | PROTO_MASK, payload)
}

/// Legacy standard header: uint16 version, uint64 job target, uint64 job source.
fn legacy(msg_type: u32, body: &[u8]) -> (u32, Vec<u8>) {
    let mut payload = Vec::with_capacity(18 + body.len());
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.extend_from_slice(&u64le(u64::MAX));
    payload.extend_from_slice(&u64le(u64::MAX));
    payload.extend_from_slice(body);
    (msg_type, payload)
}

/// Build the exact packet for an action. Also used by the dry-run path.
pub fn encode_action(action: &Action) -> Result<(u32, Vec<u8>)> {
    Ok(match action {
        Action::Place { item, position } => proto(
            EGC_SET_ITEM_POSITIONS,
            &CMsgSetItemPositions {
                item_positions: vec![ItemPosition {
                    item_id: *item,
                    position: crate::inventory::position_to_token(*position),
                }],
            },
        ),

        Action::UseItem { item } => proto(
            EGC_USE_ITEM,
            &CMsgUseItem {
                item_id: Some(*item),
                ..Default::default()
            },
        ),

        Action::UnlockCrate { key, item } => {
            let tool = if *key == 0 { INVALID_ITEM_ID } else { *key };
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&u64le(tool));
            body.extend_from_slice(&u64le(*item));
            legacy(EGC_UNLOCK_CRATE, &body)
        }

        Action::Craft { items, recipe } => {
            // MsgGCCraft_t: int16 recipe (-2 wildcard), uint16 count, then the IDs.
            if items.len() > u16::MAX as usize {
                anyhow::bail!("craft accepts at most {} items", u16::MAX);
            }
            let mut body = Vec::with_capacity(4 + items.len() * 8);
            body.extend_from_slice(&i16le(*recipe));
            body.extend_from_slice(&u16le(items.len() as u16));
            for id in items {
                body.extend_from_slice(&u64le(*id));
            }
            legacy(EGC_CRAFT, &body)
        }

        Action::TradeUp { items } => proto(
            EGC_TRADE_UP,
            &CMsgCraftCollectionUpgrade {
                item_id: items.clone(),
            },
        ),

        Action::Delete { item } => legacy(EGC_DELETE, &u64le(*item)),

        Action::GiftWrap { wrap, item } => {
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&u64le(*wrap));
            body.extend_from_slice(&u64le(*item));
            legacy(EGC_GIFT_WRAP, &body)
        }

        Action::DeliverGift { gift, steam_id } => {
            // node-tf2's proven 16-byte shape (gift, target). Valve's third giver
            // field is ignored by the GC.
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&u64le(*gift));
            body.extend_from_slice(&u64le(*steam_id));
            legacy(EGC_DELIVER_GIFT, &body)
        }

        Action::UnwrapGift { gift } => legacy(EGC_UNWRAP_GIFT, &u64le(*gift)),

        Action::NameItem {
            nametag,
            item,
            name,
            description: _,
        } => {
            // MsgGCNameItem_t: tool, subject, bool, then a NUL-terminated varchar.
            // Valve's client never sets m_bDescription: the GC tells a Name Tag from a
            // Description Tag by the tool's defindex. Sending true would be a deviation.
            let mut body = Vec::with_capacity(17 + name.len());
            body.extend_from_slice(&u64le(*nametag));
            body.extend_from_slice(&u64le(*item));
            body.push(0);
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            legacy(EGC_NAME_ITEM, &body)
        }

        Action::RemoveName { item } => {
            let mut body = Vec::with_capacity(9);
            body.extend_from_slice(&u64le(*item));
            body.push(0); // m_bDescription = false: remove the name
            legacy(EGC_REMOVE_ITEM_NAME, &body)
        }

        Action::Paint { paint, item, .. } => {
            let mut body = Vec::with_capacity(16);
            body.extend_from_slice(&u64le(*paint));
            body.extend_from_slice(&u64le(*item));
            legacy(EGC_PAINT_ITEM, &body)
        }

        Action::RemoveAttribute { item, attribute } => proto(
            attribute.message_id(),
            &CMsgGCRemoveCustomizationAttributeSimple { item_id: Some(*item) },
        ),

        Action::SetStyle { item, style } => {
            if *style > u8::MAX as u32 {
                anyhow::bail!("style {style} is out of range (0-255)");
            }
            let mut body = Vec::with_capacity(9);
            body.extend_from_slice(&u64le(*item));
            body.push(*style as u8);
            legacy(EGC_SET_STYLE, &body)
        }

        Action::ApplyStrangePart { part, item } => proto(
            EGC_APPLY_STRANGE_PART,
            &CMsgApplyStrangePart {
                strange_part_item_id: Some(*part),
                item_item_id: Some(*item),
            },
        ),

        Action::RemoveStrangePart { item, score_type } => proto(
            EGC_REMOVE_STRANGE_PART,
            &CMsgGCRemoveStrangePart {
                item_id: Some(*item),
                strange_part_score_type: Some(*score_type),
            },
        ),

        Action::ResetStrangeScores { item } => proto(
            EGC_RESET_STRANGE_SCORES,
            &CMsgResetStrangeScores { item_id: Some(*item) },
        ),

        Action::StrangeCountTransfer { tool, src, dest } => proto(
            EGC_STRANGE_COUNT_TRANSFER,
            &CMsgApplyStrangeCountTransfer {
                tool_item_id: Some(*tool),
                item_src_item_id: Some(*src),
                item_dest_item_id: Some(*dest),
            },
        ),

        Action::ApplyXifier { xifier, item } => proto(
            EGC_APPLY_XIFIER,
            &CMsgGCCollectItem {
                collection_item_id: Some(*xifier),
                subject_item_id: Some(*item),
            },
        ),

        Action::ApplyUpgradeCard { card, item } => proto(
            EGC_APPLY_UPGRADE_CARD,
            &CMsgApplyUpgradeCard {
                upgrade_card_item_id: Some(*card),
                subject_item_id: Some(*item),
            },
        ),

        Action::RemoveUpgradeCard {
            item,
            attribute_index,
        } => proto(
            EGC_REMOVE_UPGRADE_CARD,
            &CMsgGCRemoveUpgradeCard {
                item_id: Some(*item),
                attribute_index: Some(*attribute_index),
            },
        ),

        Action::ApplyAutograph { autograph, item } => proto(
            EGC_APPLY_AUTOGRAPH,
            &CMsgApplyAutograph {
                autograph_item_id: Some(*autograph),
                item_item_id: Some(*item),
            },
        ),

        Action::ConsumePaintKit {
            source_id,
            target_defindex,
        } => proto(
            EGC_CONSUME_PAINT_KIT,
            &CMsgConsumePaintkit {
                source_id: Some(*source_id),
                target_defindex: Some(*target_defindex),
            },
        ),

        Action::Sort { sort_type } => proto(
            EGC_SORT_ITEMS,
            &CMsgSortItems {
                sort_type: *sort_type,
            },
        ),

        Action::Raw {
            msg_type,
            protobuf,
            hex,
        } => {
            let body = hex::decode(hex).map_err(|e| anyhow::anyhow!("bad hex: {e}"))?;
            if *protobuf {
                let mut payload = Vec::with_capacity(8 + body.len());
                payload.extend_from_slice(&u32le(*msg_type | PROTO_MASK));
                payload.extend_from_slice(&u32le(0));
                payload.extend_from_slice(&body);
                (*msg_type | PROTO_MASK, payload)
            } else {
                // Legacy GC messages always need the 18-byte standard header. The
                // `hex` field is the struct body only, like every other legacy arm.
                legacy(*msg_type, &body)
            }
        }
    })
}

pub fn send_action(bridge: &Bridge, action: &Action) -> Result<()> {
    let (msg_type, payload) = encode_action(action)?;
    bridge.send_raw(msg_type, &payload)
}

/// Incoming legacy messages still carry the 18-byte standard header after the msg type
/// that `Bridge::poll` strips. Detect it by its *contents*, not by length: a headerless
/// craft reply with several granted IDs can be longer than 18 bytes and must not be
/// sliced in half.
fn legacy_struct(payload: &[u8], min_len: usize) -> Option<&[u8]> {
    if payload.len() >= 18 {
        let version = u16::from_le_bytes([payload[0], payload[1]]);
        let job_target = u64::from_le_bytes(payload[2..10].try_into().ok()?);
        let job_source = u64::from_le_bytes(payload[10..18].try_into().ok()?);
        if version == 1 && job_target == u64::MAX && job_source == u64::MAX {
            // Strip the header first, then judge the body length. A short body must
            // never be decoded from the header bytes themselves.
            let body = &payload[18..];
            return if body.len() >= min_len { Some(body) } else { None };
        }
    }
    if payload.len() >= min_len {
        Some(payload)
    } else {
        None
    }
}

pub fn use_item_response(payload: &[u8]) -> Option<u32> {
    let b = legacy_struct(payload, 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

pub fn standard_response(payload: &[u8]) -> Option<u32> {
    // MsgGCStandardResponse_t { int16 m_nResponseIndex; uint32 m_eResponse; }
    let b = legacy_struct(payload, 6)?;
    Some(u32::from_le_bytes([b[2], b[3], b[4], b[5]]))
}

pub fn craft_response(payload: &[u8]) -> Option<(u32, Vec<u64>)> {
    let b = legacy_struct(payload, 8)?;
    let response = u32::from_le_bytes([b[2], b[3], b[4], b[5]]);
    let count = u16::from_le_bytes([b[6], b[7]]) as usize;
    // Check the whole frame before allocating from a GC-controlled u16.
    if b.len() < 8 + count * 8 {
        return None;
    }
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let off = 8 + i * 8;
        ids.push(u64::from_le_bytes(b[off..off + 8].try_into().ok()?));
    }
    Some((response, ids))
}

/// `CMsgDeliverGiftResponseGiver { uint32 response_code = 1; string receiver_account_name = 2; }`
pub fn deliver_gift_response(payload: &[u8]) -> Option<u32> {
    #[derive(Clone, PartialEq, prost::Message)]
    struct Reply {
        #[prost(uint32, tag = "1")]
        response_code: u32,
        #[prost(string, tag = "2")]
        receiver_account_name: String,
    }
    Reply::decode(payload).ok().map(|r| r.response_code)
}

/// Message IDs worth waiting for after each action. Everything else is verified by a
/// fresh SO cache refresh, which is the only trustworthy confirmation.
pub fn response_ids(action: &Action) -> &'static [u32] {
    match action {
        Action::UseItem { .. } => &[EGC_USE_ITEM_RESPONSE],
        Action::UnlockCrate { .. } => &[EGC_UNLOCK_CRATE_RESPONSE],
        Action::Craft { .. } => &[EGC_CRAFT_RESPONSE],
        Action::GiftWrap { .. } => &[EGC_GIFT_WRAP_RESPONSE],
        Action::Paint { .. } => &[EGC_PAINT_ITEM_RESPONSE],
        Action::UnwrapGift { .. } => &[EGC_UNWRAP_GIFT_RESPONSE],
        Action::DeliverGift { .. } => &[EGC_DELIVER_GIFT_GIVER],
        Action::ApplyXifier { .. } => &[EGC_APPLY_XIFIER_RESPONSE],
        Action::Sort { .. } => &[EGC_BACKPACK_SORT_FINISHED],
        _ => &[],
    }
}

/// Interpret a response message into one line for the report.
pub fn interpret_response(action: &Action, msg_type: u32, payload: &[u8]) -> String {
    if matches!(action, Action::Sort { .. }) && msg_type == EGC_BACKPACK_SORT_FINISHED {
        return format!("type {msg_type}: backpack sort finished");
    }
    if matches!(action, Action::Craft { .. }) {
        return match craft_response(payload) {
            Some((code, ids)) if ids.is_empty() => format!("type {msg_type}: response {code}"),
            Some((code, ids)) => {
                format!("type {msg_type}: response {code}, granted item IDs: {ids:?}")
            }
            None => format!("type {msg_type}: unrecognised response body"),
        };
    }
    let code = match action {
        Action::UseItem { .. } => use_item_response(payload),
        Action::DeliverGift { .. } => deliver_gift_response(payload),
        _ => standard_response(payload),
    };
    match code {
        Some(0) => format!("type {msg_type}: OK (0)"),
        Some(c) if matches!(action, Action::UseItem { .. }) && USE_ITEM_OK.contains(&c) => {
            format!("type {msg_type}: item used, items granted ({c})")
        }
        Some(c) => format!("type {msg_type}: response code {c} (non-zero)"),
        None => format!("type {msg_type}: unrecognised response body"),
    }
}

/// Is this response text a success? Used to decide whether to tell the user to check
/// tradability/ownership before retrying.
pub fn response_is_ok(action: &Action, text: &str) -> bool {
    if text.contains("OK (0)")
        || text.contains("response 0")
        || text.contains("items granted")
        || text.contains("sort finished")
    {
        return true;
    }
    // No fallback: if a reply was received, only an explicit OK code is success.
    let _ = action;
    false
}

// These generated messages are part of the same protocol family and are kept available
// for the raw-packet path even though no high-level action uses them yet.
#[allow(dead_code)]
fn _protocol_family_is_documented(
    _: CMsgApplyToolToItem,
    _: CMsgGCRemoveStrangePart,
    _: CMsgResetStrangeScores,
) {
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::RemovableAttribute;

    #[test]
    fn use_item_has_the_documented_tags() {
        let msg = CMsgUseItem {
            item_id: Some(42),
            ..Default::default()
        };
        assert_eq!(msg.encode_to_vec(), vec![0x08, 0x2a]); // field 1, varint 42
    }

    #[test]
    fn use_item_packet_is_masked_and_framed() {
        let (msg_type, payload) = encode_action(&Action::UseItem { item: 42 }).unwrap();
        assert_eq!(msg_type, 0x8000_0401);
        assert_eq!(&payload[..8], &[0x01, 0x04, 0x00, 0x80, 0, 0, 0, 0]);
        assert_eq!(&payload[8..], &[0x08, 0x2a]);
    }

    #[test]
    fn unlock_crate_packet_is_16_bytes_after_header() {
        let (msg_type, payload) =
            encode_action(&Action::UnlockCrate { key: 7, item: 9 }).unwrap();
        assert_eq!(msg_type, 1007);
        assert_eq!(payload.len(), 18 + 16);
        assert_eq!(&payload[18..26], &7u64.to_le_bytes());
        assert_eq!(&payload[26..34], &9u64.to_le_bytes());
    }

    #[test]
    fn keyless_case_uses_invalid_item_id() {
        let (_, payload) = encode_action(&Action::UnlockCrate { key: 0, item: 9 }).unwrap();
        assert_eq!(&payload[18..26], &INVALID_ITEM_ID.to_le_bytes());
    }

    fn legacy_frame(body: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(18 + body.len());
        frame.extend_from_slice(&1u16.to_le_bytes());
        frame.extend_from_slice(&u64::MAX.to_le_bytes());
        frame.extend_from_slice(&u64::MAX.to_le_bytes());
        frame.extend_from_slice(body);
        frame
    }

    #[test]
    fn legacy_responses_decode() {
        assert_eq!(
            use_item_response(&legacy_frame(&4u32.to_le_bytes())),
            Some(4) // ItemsGranted
        );

        let mut body = Vec::new();
        body.extend_from_slice(&7i16.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(standard_response(&legacy_frame(&body)), Some(0));
    }

    #[test]
    fn craft_response_lists_granted_ids() {
        let mut body = Vec::new();
        body.extend_from_slice(&(-2i16).to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&2u16.to_le_bytes());
        body.extend_from_slice(&11u64.to_le_bytes());
        body.extend_from_slice(&12u64.to_le_bytes());
        assert_eq!(craft_response(&legacy_frame(&body)), Some((0, vec![11, 12])));
        // A headerless response with many IDs must not be sliced at byte 18.
        assert_eq!(craft_response(&body), Some((0, vec![11, 12])));
    }

    #[test]
    fn paint_packet_is_the_16_byte_legacy_struct() {
        let (msg_type, payload) = encode_action(&Action::Paint {
            paint: 11,
            item: 22,
            pattern: 0,
        })
        .unwrap();
        assert_eq!(msg_type, 1009);
        assert_eq!(payload.len(), 18 + 16);
        assert_eq!(&payload[18..26], &11u64.to_le_bytes());
        assert_eq!(&payload[26..34], &22u64.to_le_bytes());
    }

    #[test]
    fn place_packet_uses_the_new_format_position_token() {
        let (msg_type, payload) =
            encode_action(&Action::Place { item: 7, position: 3 }).unwrap();
        assert_eq!(msg_type, 0x80000000 | 1100);
        // CMsgSetItemPositions.item_positions (field 1, length-delimited), then
        // ItemPosition { item_id: 7, position: 0x80000003 }.
        assert_eq!(payload[8], 0x0a);
        assert_eq!(payload[9], 8);
        assert_eq!(&payload[10..12], &[0x08, 0x07]);
        assert_eq!(payload[12], 0x10);
        assert_eq!(&payload[13..18], &[0x83, 0x80, 0x80, 0x80, 0x08]);
    }

    #[test]
    fn craft_packet_has_recipe_count_and_ids() {
        let (msg_type, payload) = encode_action(&Action::Craft {
            items: vec![7, 8, 9],
            recipe: -2,
        })
        .unwrap();
        assert_eq!(msg_type, 1002);
        assert_eq!(&payload[18..20], &(-2i16).to_le_bytes());
        assert_eq!(&payload[20..22], &3u16.to_le_bytes());
        assert_eq!(&payload[22..30], &7u64.to_le_bytes());
        assert_eq!(payload.len(), 18 + 4 + 24);
    }

    #[test]
    fn name_item_packet_carries_a_nul_terminated_name() {
        let (msg_type, payload) = encode_action(&Action::NameItem {
            nametag: 1,
            item: 2,
            name: "Hi".into(),
            description: false,
        })
        .unwrap();
        assert_eq!(msg_type, 1006);
        assert_eq!(&payload[18..26], &1u64.to_le_bytes());
        assert_eq!(&payload[26..34], &2u64.to_le_bytes());
        assert_eq!(payload[34], 0);
        assert_eq!(&payload[35..38], b"Hi\0");
    }

    #[test]
    fn rare_action_packets_have_the_documented_tags() {
        let (t, p) = encode_action(&Action::RemoveStrangePart {
            item: 5,
            score_type: 3,
        })
        .unwrap();
        assert_eq!(t, 0x80000000 | 1073);
        assert_eq!(&p[8..], &[0x08, 0x05, 0x10, 0x03]);

        let (t, p) = encode_action(&Action::ConsumePaintKit {
            source_id: 9,
            target_defindex: 42,
        })
        .unwrap();
        assert_eq!(t, 0x80000000 | 6565);
        // fixed64 field 1: tag 0x09, then 8 LE bytes; uint32 field 2: 0x10, 42.
        assert_eq!(p[8], 0x09);
        assert_eq!(&p[9..17], &9u64.to_le_bytes());
        assert_eq!(&p[17..], &[0x10, 0x2a]);
    }

    #[test]
    fn remove_attribute_ids_match_the_enums() {
        assert_eq!(RemovableAttribute::Paint.message_id(), 1031);
        assert_eq!(RemovableAttribute::Festivizer.message_id(), 2572);
    }
}
