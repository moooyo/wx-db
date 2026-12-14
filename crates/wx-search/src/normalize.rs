/// Returns true if `ch` is in the primary CJK Unified Ideographs / Extension blocks.
#[inline]
pub fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
    )
}

/// Deterministic 1:1 character normalization:
/// - Full-width ASCII (`！`..`～`) -> half-width ASCII
/// - Ideographic space (`\u{3000}`) -> `' '`
/// - ASCII uppercase -> lowercase
/// - Common Traditional Chinese -> Simplified Chinese (strict 1:1 char mapping)
#[inline]
pub fn normalize_char(ch: char) -> char {
    let c = match ch as u32 {
        0xFF01..=0xFF5E => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
        0x3000 => ' ',
        _ => ch,
    };
    if c.is_ascii_uppercase() {
        return c.to_ascii_lowercase();
    }
    trad_to_simp_1to1(c)
}

/// Normalize a string and return `(normalized_chars, original_utf8_byte_spans)`.
///
/// Every entry `i` in `orig_spans` maps `norm_chars[i]` back to the exact `(start, end)` UTF-8
/// byte range in `raw`, guaranteeing zero offset drift for full-width or Traditional characters.
pub fn normalize_with_spans(raw: &str) -> (Vec<char>, Vec<(usize, usize)>) {
    let mut chars = Vec::with_capacity(raw.len() / 2);
    let mut spans = Vec::with_capacity(raw.len() / 2);
    for (byte_idx, ch) in raw.char_indices() {
        chars.push(normalize_char(ch));
        spans.push((byte_idx, byte_idx + ch.len_utf8()));
    }
    (chars, spans)
}

pub fn normalize_string(raw: &str) -> String {
    raw.chars().map(normalize_char).collect()
}

/// Compact built-in 1:1 Traditional -> Simplified map covering high-frequency daily, chat,
/// and payment characters without any external dictionary dependency.
#[inline]
fn trad_to_simp_1to1(ch: char) -> char {
    match ch {
        '銀' => '银', '帳' => '账', '賬' => '账', '轉' => '转', '發' => '发',
        '開' => '开', '關' => '关', '會' => '会', '國' => '国', '東' => '东',
        '車' => '车', '門' => '门', '問' => '问', '電' => '电', '話' => '话',
        '機' => '机', '買' => '买', '賣' => '卖', '錢' => '钱', '紅' => '红',
        '優' => '优', '減' => '减', '點' => '点', '飯' => '饭', '麵' => '面',
        '書' => '书', '學' => '学', '業' => '业', '時' => '时', '間' => '间',
        '廣' => '广', '場' => '场', '請' => '请', '謝' => '谢', '說' => '说',
        '記' => '记', '錄' => '录', '圖' => '图', '語' => '语', '視' => '视',
        '頻' => '频', '連' => '连', '網' => '网', '訊' => '讯', '體' => '体',
        '驗' => '验', '證' => '证', '號' => '号', '碼' => '码', '報' => '报',
        '銷' => '销', '單' => '单', '結' => '结', '還' => '还', '餘' => '余',
        '額' => '额', '費' => '费', '稅' => '税', '飛' => '飞', '萬' => '万',
        '億' => '亿', '條' => '条', '個' => '个', '這' => '这', '沒' => '没',
        '為' => '为', '與' => '与', '對' => '对', '從' => '从', '來' => '来',
        '進' => '进', '過' => '过', '後' => '后', '裡' => '里', '嗎' => '吗',
        '讓' => '让', '給' => '给', '經' => '经', '當' => '当', '實' => '实',
        '際' => '际', '現' => '现', '動' => '动', '務' => '务', '應' => '应',
        '該' => '该', '總' => '总', '計' => '计', '劃' => '划', '區' => '区',
        '處' => '处', '備' => '备', '註' => '注', '資' => '资', '料' => '料',
        '檔' => '档', '案' => '案', '傳' => '传', '輸' => '输', '設' => '设',
        '置' => '置', '統' => '统', '係' => '系', '繫' => '系', '數' => '数',
        '據' => '据', '庫' => '库', '搜' => '搜', '尋' => '寻', '找' => '找',
        '錯' => '错', '誤' => '误', '題' => '题', '復' => '复', '複' => '复',
        '習' => '习', '準' => '准', '確' => '确', '認' => '认', '識' => '识',
        '評' => '评', '論' => '论', '議' => '议', '決' => '决', '定' => '定',
        '選' => '选', '擇' => '择', '項' => '项', '目' => '目', '標' => '标',
        '簽' => '签', '約' => '约', '訂' => '订', '購' => '购', '物' => '物',
        '貨' => '货', '運' => '运', '遞' => '递', '郵' => '邮', '箱' => '箱',
        '鍵' => '键', '盤' => '盘', '屏' => '屏', '幕' => '幕', '軟' => '软',
        '硬' => '硬', '雲' => '云', '端' => '端', '服' => '服',
        '器' => '器', '線' => '线', '路' => '路', '衛' => '卫', '星' => '星',
        '樂' => '乐', '歡' => '欢', '迎' => '迎', '愛' => '爱', '親' => '亲',
        '友' => '友', '師' => '师', '長' => '长', '張' => '张', '陳' => '陈',
        '劉' => '刘', '黃' => '黄', '趙' => '赵', '孫' => '孙', '週' => '周',
        '歲' => '岁', '氣' => '气', '溫' => '温', '熱' => '热',
        '醫' => '医', '院' => '院', '藥' => '药', '護' => '护', '險' => '险',
        '獎' => '奖', '勵' => '励', '積' => '积', '分' => '分', '券' => '券',
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_fullwidth_case_and_traditional_with_exact_spans() {
        let raw = "Ａ座銀行";
        let (chars, spans) = normalize_with_spans(raw);
        let norm: String = chars.iter().collect();
        assert_eq!(norm, "a座银行");
        assert_eq!(&raw[spans[0].0..spans[0].1], "Ａ");
        assert_eq!(&raw[spans[2].0..spans[2].1], "銀");
        assert_eq!(&raw[spans[3].0..spans[3].1], "行");
    }
}
