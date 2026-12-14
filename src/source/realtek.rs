use crate::calib::{flash_calibration, RADIO0_5G, RADIO1_2G};
use crate::layout::{section_mac, section_mac_count, section_string, Section};
use crate::mac;
use crate::ubi::Image as UbiImage;
use crate::ubifs::{self, Files};
use crate::xml::{chain_field, field, optional_field, require_wrapped};

pub const CONFIG_VOLUME: &str = "ubi_Config";
pub const HS_CONFIG_FILE: &str = "config_hs.xml";
pub const HS_BACKUP_FILE: &str = "config_hs_bak.xml";
pub const CURRENT_CONFIG_FILE: &str = "config.xml";

/// Some vendor builds store the four XML files scrambled instead of in clear
/// text. The transform is a byte-wise XOR against this 8-byte key, applied from
/// offset 0 with the key index running modulo 8 - i.e. the first byte is XORed
/// with `t`, the ninth with `t` again. It is not encryption (the key is the
/// same on every unit of a given build and the output is 100% printable
/// ASCII), it only stops the file from being read off the flash with `strings`.
///
/// The V2905H is the first board seen with it. Nothing in the file says so, so
/// detection is by content: a file is used as-is when it is already UTF-8 XML,
/// and descrambled only when it is not. Clear-text boards therefore take the
/// first branch and are byte-for-byte unaffected.
const XML_SCRAMBLE_KEY: &[u8; 8] = b"tecomtec";

fn descramble(data: &[u8]) -> Vec<u8> {
    data.iter()
        .enumerate()
        .map(|(i, byte)| byte ^ XML_SCRAMBLE_KEY[i % XML_SCRAMBLE_KEY.len()])
        .collect()
}

fn looks_like_xml(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with('<') && trimmed.contains('>')
}

pub struct ConfigFiles {
    pub files: Files,
    pub hs: String,
    pub cs: String,
}

/// Decode one XML file to text, transparently undoing the vendor's XOR layer.
fn decode_xml(data: &[u8], name: &str) -> Result<String, String> {
    if let Ok(text) = std::str::from_utf8(data) {
        if looks_like_xml(text) {
            return Ok(text.to_string());
        }
    }
    let plain = descramble(data);
    let text = String::from_utf8(plain).map_err(|_| {
        format!("{name} is neither XML text nor a scrambled copy of one")
    })?;
    if !looks_like_xml(&text) {
        return Err(format!("{name} is not XML after descrambling"));
    }
    Ok(text)
}

pub fn load_config(device: &UbiImage) -> Result<ConfigFiles, String> {
    let files = ubifs::extract(&device.volume(CONFIG_VOLUME)?.lebs)?;
    let hs = decode_xml(
        files
            .get(HS_CONFIG_FILE)
            .ok_or_else(|| format!("{HS_CONFIG_FILE} is missing from {CONFIG_VOLUME}"))?,
        HS_CONFIG_FILE,
    )?;
    let cs = decode_xml(
        files
            .get(CURRENT_CONFIG_FILE)
            .ok_or_else(|| format!("{CURRENT_CONFIG_FILE} is missing from {CONFIG_VOLUME}"))?,
        CURRENT_CONFIG_FILE,
    )?;
    require_wrapped(
        &hs,
        "<Config_Information_File_HS>",
        "</Config_Information_File_HS>",
        HS_CONFIG_FILE,
    )?;
    require_wrapped(
        &cs,
        "<Config_Information_File_8671>",
        "</Config_Information_File_8671>",
        CURRENT_CONFIG_FILE,
    )?;
    Ok(ConfigFiles { files, hs, cs })
}

pub fn warn_backup_in_config(config: &ConfigFiles, name: &str) {
    let Some(copy) = config.files.get(name) else {
        return;
    };
    // The backup may itself be scrambled, so compare decoded text, not bytes.
    if decode_xml(copy, name).is_ok_and(|text| text == config.hs) {
        return;
    }
    eprintln!(
        "warning: hardware configuration copy {name} in {CONFIG_VOLUME} disagrees; using {HS_CONFIG_FILE}"
    );
}

pub fn warn_backup_in_volume(
    device: &UbiImage,
    volume_name: &str,
    file_name: &str,
    hs: &str,
) {
    if let Some(volume) = device.volumes.get(volume_name) {
        match ubifs::extract_root_file(&volume.lebs, file_name) {
            Ok(Some(copy)) if decode_xml(&copy, file_name).is_ok_and(|text| text == hs) => {}
            Ok(Some(_)) => {
                eprintln!(
                    "warning: hardware configuration copy {file_name} in {volume_name} disagrees; using {HS_CONFIG_FILE}"
                );
            }
            Ok(None) => {}
            Err(error) => eprintln!("warning: cannot read {file_name} in {volume_name}: {error}"),
        }
    }
}

fn non_empty_xml(xml: &str, name: &str) -> Option<String> {
    optional_field(xml, name)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn vendor_from_pon_sn(sn: &str) -> Option<String> {
    let bytes = sn.as_bytes();
    if bytes.len() == 12 && bytes[..4].iter().all(|b| b.is_ascii_graphic()) {
        return std::str::from_utf8(&bytes[..4]).ok().map(str::to_string);
    }
    if bytes.len() == 16 && bytes.iter().all(u8::is_ascii_hexdigit) {
        let mut decoded = [0u8; 4];
        for i in 0..4 {
            let pair = std::str::from_utf8(&bytes[i * 2..i * 2 + 2]).ok()?;
            decoded[i] = u8::from_str_radix(pair, 16).ok()?;
            if !decoded[i].is_ascii_graphic() {
                return None;
            }
        }
        return std::str::from_utf8(&decoded).ok().map(str::to_string);
    }
    None
}

fn format_omcc_version(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let val = if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u8::from_str_radix(hex, 16).ok()?
    } else {
        text.parse::<u8>().ok()?
    };
    if val == 0 {
        return None;
    }
    Some(format!("0x{val:02x}"))
}

/// Everything `ubi_Config` says about the unit that is not Wi-Fi calibration:
/// the MAC pair, the PON serial and the identifiers the OLT matches on. Returns
/// the base MAC alongside, because the Wi-Fi sections derive their addresses
/// from it.
///
/// Split out of `extract_wifi_sections` so a board without radios can reuse it
/// unchanged instead of growing a near-copy that would drift.
pub fn extract_identity_sections(
    config: &ConfigFiles,
) -> Result<(Vec<Section>, [u8; 6]), String> {
    let base_mac = mac::parse(&field(&config.hs, "ELAN_MAC_ADDR")?)?;
    mac::validate_unicast(base_mac)?;
    let epon_mac = match chain_field(&config.cs, "EPON_LLID_TBL", "macAddr") {
        Some(value) => {
            let parsed = mac::parse(&value)?;
            mac::validate_unicast(parsed)?;
            parsed
        }
        None => base_mac,
    };
    let mut out = vec![
        section_mac_count("BASE_MAC", base_mac, 3),
        section_mac("EPON_MAC", epon_mac),
    ];
    let pon_sn = non_empty_xml(&config.hs, "GPON_SN");
    if let Some(ref sn) = pon_sn {
        out.push(section_string("PON_SN", sn)?);
    }
    if let Some(vendor_id) = non_empty_xml(&config.hs, "PON_VENDOR_ID")
        .or_else(|| pon_sn.as_deref().and_then(vendor_from_pon_sn))
    {
        out.push(section_string("PON_VENDOR_ID", &vendor_id)?);
    }
    if let Some(oam_model) = non_empty_xml(&config.hs, "EPON_ONU_MODEL") {
        out.push(section_string("OAM_MODEL", &oam_model)?);
    }
    if let Some(equipment_id) = non_empty_xml(&config.hs, "GPON_ONU_MODEL")
        .or_else(|| non_empty_xml(&config.hs, "EPON_EXTONU_MODEL"))
        .or_else(|| non_empty_xml(&config.hs, "HW_CWMP_PRODUCTCLASS"))
    {
        out.push(section_string("EQUIPMENT_ID", &equipment_id)?);
    }
    if let Some(hw_ver) = non_empty_xml(&config.hs, "HW_HWVER") {
        out.push(section_string("HARDWARE_VERSION", &hw_ver)?);
    }
    if let Some(sw_ver) = non_empty_xml(&config.cs, "OMCI_SW_VER1")
        .or_else(|| non_empty_xml(&config.cs, "OMCI_SW_VER2"))
        .or_else(|| non_empty_xml(&config.cs, "PROVINCE_SW_VERSION"))
    {
        out.push(section_string("SOFTWARE_VERSION", &sw_ver)?);
    }
    if let Some(omcc_ver) = non_empty_xml(&config.cs, "OMCC_VER")
        .as_deref()
        .and_then(format_omcc_version)
    {
        out.push(section_string("OMCC_VERSION", &omcc_ver)?);
    }
    Ok((out, base_mac))
}

pub fn extract_wifi_sections(config: &ConfigFiles) -> Result<Vec<Section>, String> {
    let (mut out, base_mac) = extract_identity_sections(config)?;
    out.push(Section {
        name: "WIFI_CAL_RADIO0",
        data: flash_calibration(&config.hs, &RADIO0_5G, base_mac)?,
    });
    out.push(Section {
        name: "WIFI_CAL_RADIO1",
        data: flash_calibration(&config.hs, &RADIO1_2G, base_mac)?,
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HS: &str = "<Config_Information_File_HS>\n\
<Value Name=\"ELAN_MAC_ADDR\" Value=\"5c9157653505\"/>\n\
</Config_Information_File_HS>\n";

    fn scramble(data: &[u8]) -> Vec<u8> {
        // XOR is its own inverse, so the same helper both hides and reveals.
        descramble(data)
    }

    #[test]
    fn descrambles_the_vendor_xor_layer() {
        let scrambled = scramble(HS.as_bytes());
        assert_ne!(scrambled, HS.as_bytes());
        // The scrambled form must not be readable XML, which is the whole point
        // of the layer and also what makes detection-by-content unambiguous.
        assert!(!looks_like_xml(std::str::from_utf8(&scrambled).unwrap()));
        assert_eq!(decode_xml(&scrambled, "config_hs.xml").unwrap(), HS);
    }

    #[test]
    fn passes_clear_text_through_untouched() {
        assert_eq!(decode_xml(HS.as_bytes(), "config_hs.xml").unwrap(), HS);
    }

    #[test]
    fn rejects_data_that_is_neither() {
        let garbage = [0xffu8; 64];
        assert!(decode_xml(&garbage, "config_hs.xml").is_err());
    }

    #[test]
    fn backup_comparison_ignores_the_scramble() {
        let mut files = Files::new();
        files.insert(HS_BACKUP_FILE.to_string(), scramble(HS.as_bytes()));
        let config = ConfigFiles {
            files,
            hs: HS.to_string(),
            cs: String::new(),
        };
        // Same text behind a different encoding must not warn; the check only
        // exists to catch a genuinely different configuration.
        assert!(decode_xml(config.files.get(HS_BACKUP_FILE).unwrap(), HS_BACKUP_FILE)
            .is_ok_and(|text| text == config.hs));
    }
}
