//! Builders shared by the in-memory row transform and actual BIFF8 save/reopen tests.
use super::{CF, CF12, CFEX, CONDFMT, CONDFMT12};

pub(super) fn push_ref8u(out: &mut Vec<u8>, (r1, r2, c1, c2): (u16, u16, u16, u16)) {
    out.extend_from_slice(&r1.to_le_bytes());
    out.extend_from_slice(&r2.to_le_bytes());
    out.extend_from_slice(&c1.to_le_bytes());
    out.extend_from_slice(&c2.to_le_bytes());
}

fn bbox_of(ranges: &[(u16, u16, u16, u16)]) -> (u16, u16, u16, u16) {
    let mut br1 = u16::MAX;
    let mut br2 = 0u16;
    let mut bc1 = u16::MAX;
    let mut bc2 = 0u16;
    for &(r1, r2, c1, c2) in ranges {
        br1 = br1.min(r1);
        br2 = br2.max(r2);
        bc1 = bc1.min(c1);
        bc2 = bc2.max(c2);
    }
    (br1, br2, bc1, bc2)
}

pub(super) fn build_condfmt(nid: u16, ccf: u16, ranges: &[(u16, u16, u16, u16)]) -> Vec<u8> {
    let bb = bbox_of(ranges);
    let mut out = Vec::with_capacity(14 + ranges.len() * 8);
    out.extend_from_slice(&ccf.to_le_bytes());
    out.extend_from_slice(&(nid << 1).to_le_bytes());
    push_ref8u(&mut out, bb);
    out.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
    for &r in ranges {
        push_ref8u(&mut out, r);
    }
    out
}

pub(super) fn build_minimal_cf_cellis_gt_zero() -> Vec<u8> {
    // ct=1 (CellIs), cp=5 (Greater), cbf1=3 (PtgInt 0), cbf2=0, empty DXFN (6B)
    let mut out = Vec::new();
    out.push(1);
    out.push(5);
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0x803F_FFFFu32.to_le_bytes()); // DXFN flags1 (no blocks)
    out.extend_from_slice(&0x8002u16.to_le_bytes()); // DXFN flags2
    out.extend_from_slice(&[0x1E, 0x00, 0x00]); // PtgInt(0)
    out
}

pub(super) fn build_condfmt12(nid: u16, ccf: u16, ranges: &[(u16, u16, u16, u16)]) -> Vec<u8> {
    let bb = bbox_of(ranges);
    let mut out = Vec::with_capacity(26 + ranges.len() * 8);
    // FrtRefHeaderU (12B)
    out.extend_from_slice(&CONDFMT12.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // grbitFrt (fRef=1)
    push_ref8u(&mut out, bb);
    // ccf(2) + grbit(2) + refBound(8) + SqRefU
    out.extend_from_slice(&ccf.to_le_bytes());
    out.extend_from_slice(&(nid << 1).to_le_bytes());
    push_ref8u(&mut out, bb);
    out.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
    for &r in ranges {
        push_ref8u(&mut out, r);
    }
    out
}

pub(super) fn build_cfex_cf12(hdr_ref: (u16, u16, u16, u16), nid: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(18);
    out.extend_from_slice(&CFEX.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // grbitFrt
    push_ref8u(&mut out, hdr_ref);
    out.extend_from_slice(&1u32.to_le_bytes()); // fIsCF12 = 1
    out.extend_from_slice(&nid.to_le_bytes());
    out
}

pub(super) fn build_dxfn12_empty() -> Vec<u8> {
    // MS-XLS §2.5.94: when cbDxf == 0, DXFN12 is 6 bytes (cbDxf(4)=0 + reserved(2)=0)
    vec![0u8; 6]
}

pub(super) fn build_cf12(
    ct: u8,
    cp: u8,
    dxf12: &[u8],
    rgce1: &[u8],
    rgce2: &[u8],
    rgce3: &[u8],
    priority: u16,
    template: u16,
    rgb_ct: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    // FrtHeader (12B)
    out.extend_from_slice(&CF12.to_le_bytes());
    out.extend_from_slice(&[0u8; 10]);
    out.push(ct);
    out.push(cp);
    out.extend_from_slice(&(rgce1.len() as u16).to_le_bytes());
    out.extend_from_slice(&(rgce2.len() as u16).to_le_bytes());
    out.extend_from_slice(dxf12);
    out.extend_from_slice(rgce1);
    out.extend_from_slice(rgce2);
    out.extend_from_slice(&(rgce3.len() as u16).to_le_bytes());
    out.extend_from_slice(rgce3);
    out.push(0x01); // flags
    out.extend_from_slice(&priority.to_le_bytes());
    out.extend_from_slice(&template.to_le_bytes());
    out.push(16); // cbTemplateParm = 16
    out.extend_from_slice(&[0u8; 16]); // rgbTemplateParms
    out.extend_from_slice(rgb_ct);
    out
}

/// Reproduce the two WPS rule sets without any user content. The last four
/// ranges extend to row 65535. The linked CFEX records start with empty boxes.
pub(super) fn rules(index: usize) -> Vec<(u16, Vec<u8>)> {
    let (count, base, pinned, last) = match index {
        0 => (8u16, 27, 52, 19),
        5 => (866u16, 2360, 5197, 6825),
        _ => panic!("unexpected fixture index"),
    };
    let mut records = Vec::new();
    let mut links = Vec::new();
    for i in 0..count / 2 {
        let (id, ranges) = if i == count / 2 - 1 {
            (pinned, vec![(0, 1, 13, 13), (last, u16::MAX, 13, 13)])
        } else {
            let row = if index == 0 { 15 + 2 * i } else { 3324 + i };
            let id = if index == 0 { base + 6 * i } else { base + i };
            (id, vec![(row, row, 13, 13)])
        };
        records.push((CONDFMT, build_condfmt(id, 1, &ranges)));
        records.push((CF, build_minimal_cf_cellis_gt_zero()));
        links.extend([id, id]);
    }
    let empty = build_dxfn12_empty();
    if index == 0 {
        records.push((CONDFMT12, build_condfmt12(23, 1, &[(12, 12, 67, 67)])));
        records.push((CF12, build_cf12(1, 5, &empty, &[0x1e, 0, 0], &[], &[], 1, 0, &[])));
    }
    // PtgStr("X"), PtgRef relative (0,0), PtgEq.
    let expr = [0x17, 1, 0, b'X', 0x44, 0, 0, 0, 0xc0, 0x0b];
    for (i, id) in links.into_iter().enumerate() {
        records.push((CFEX, build_cfex_cf12((0, 0, 0, 0), id)));
        records.push((CF12, build_cf12(2, 0, &empty, &expr, &[], &[], i as u16 + 2, 1, &[])));
    }
    records
}

pub(super) fn supplied_path() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("CELLAN_CF12_WPS_XLS").map(std::path::PathBuf::from);
    if let Some(p) = &path {
        assert!(p.is_absolute() && p.is_file(), "CELLAN_CF12_WPS_XLS must name an existing file");
        eprintln!("CF12 input: supplied workbook (read only)");
    } else {
        eprintln!("CF12 input: synthetic 9 + 866 rules. External WPS workbook not run.");
    }
    path
}
