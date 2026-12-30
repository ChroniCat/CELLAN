use super::{HashMap, MAX_IMAGE_PIXELS, PdfImportError, PdfObj};
use fax::decoder::{DecodeStatus, Group4Decoder};

pub(super) fn group4(
    bytes: &[u8],
    dict: &HashMap<String, PdfObj>,
    parms: Option<&HashMap<String, PdfObj>>,
) -> Result<Vec<u8>, PdfImportError> {
    let invalid = || {
        PdfImportError::CorruptStructure(
            "传真扫描页不完整或参数不受支持。请另存为黑白 Group 4 或 PNG 后导入".into(),
        )
    };
    let params = parms.ok_or_else(invalid)?;
    let integer = |key: &str, fallback| match params.get(key) {
        Some(PdfObj::Int(n)) => Ok(*n),
        None => Ok(fallback),
        _ => Err(invalid()),
    };
    let flag = |key: &str, fallback| match params.get(key) {
        Some(PdfObj::Bool(b)) => Ok(*b),
        None => Ok(fallback),
        _ => Err(invalid()),
    };
    let dim = |key: &str| match dict.get(key) {
        Some(PdfObj::Int(n)) if (1..=i64::from(u16::MAX)).contains(n) => Ok(*n as usize),
        _ => Err(invalid()),
    };
    let width = dim("Width")?;
    let height = dim("Height")?;
    let rows = integer("Rows", 0)?;
    let eob = flag("EndOfBlock", true)?;
    if width * height > MAX_IMAGE_PIXELS
        || !matches!(dict.get("BitsPerComponent"), Some(PdfObj::Int(1)))
        || integer("K", 0)? >= 0
        || integer("Columns", 1728)? != width as i64
        || (rows != height as i64 && !(rows == 0 && eob))
        || flag("EndOfLine", false)?
        || flag("EncodedByteAlign", false)?
        || integer("DamagedRowsBeforeError", 0)? != 0
    {
        return Err(invalid());
    }
    let black_is_one = flag("BlackIs1", false)?;
    let stride = width.div_ceil(8);
    let mut data = vec![0; stride * height];
    // 每个像素最多一个颜色切换，限制单行消耗以免损坏的零长度游程无限堆积。
    let row_limit = 16 + width * 4;
    let budget = std::cell::Cell::new(row_limit);
    let reader = bytes.iter().copied().map(|b| {
        budget.set(budget.get().checked_sub(1).ok_or(())?);
        Ok::<u8, ()>(b)
    });
    let mut decoder = Group4Decoder::new(reader, width as u16).map_err(|_| invalid())?;
    for row in data.chunks_exact_mut(stride) {
        budget.set(row_limit);
        // 不能用便捷接口自动补齐提前结束的缺行。
        if !matches!(decoder.advance(), Ok(DecodeStatus::Incomplete))
            || decoder.transition().len() > width
            || !decoder.transition().windows(2).all(|w| w[0] < w[1])
        {
            return Err(invalid());
        }
        for (x, color) in decoder.line().pels().enumerate() {
            if (color == fax::Color::Black) == black_is_one {
                row[x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    if eob && !matches!(decoder.advance(), Ok(DecodeStatus::End)) {
        return Err(invalid());
    }
    Ok(data)
}
