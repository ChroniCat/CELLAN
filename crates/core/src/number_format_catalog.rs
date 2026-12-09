//! 内置数字格式预设目录（对标并超越 WPS / Excel「设置单元格格式 → 数字」）：
//! - 日期（26 种，含中文、农历/中文小写、国际、日期时间）
//! - 时间（17 种，含 24h、AM/PM、中文上午/下午、累计工时 `[h]:mm:ss`）
//! - 分数（9 种完整 Excel/WPS 标准分数，含固定分母 2/4/8/16/10/100）
//! - 特殊（邮政编码、中文大小写/逐位大写、人民币大写、单位：万/百万/千万/亿/千/十万/十亿/自适应、
//!   正负号与红涨绿跌、手机号/座机/银行卡/全角、财务快捷）
//! - 自定义模板（38 种常用金融/会计/工程模板 + 一键插入令牌）

#[derive(Clone, Copy, Debug)]
pub struct DatePreset {
    pub code: &'static str,
    /// 1 = 中文/ISO，2 = 国际格式，3 = 日期时间
    pub group: u8,
    pub zh_note: &'static str,
    pub en_note: &'static str,
}

pub const DATE_PRESETS: &[DatePreset] = &[
    // 1. 中文与 ISO 常用
    DatePreset { code: "yyyy-mm-dd", group: 1, zh_note: "ISO 标准日期", en_note: "ISO Date" },
    DatePreset { code: "yyyy/m/d", group: 1, zh_note: "斜杠简写", en_note: "Slash Short" },
    DatePreset { code: "yyyy/mm/dd", group: 1, zh_note: "斜杠补零", en_note: "Slash Padded" },
    DatePreset { code: "yyyy.m.d", group: 1, zh_note: "点分日期", en_note: "Dot Date" },
    DatePreset { code: "yyyy.mm.dd", group: 1, zh_note: "点分补零", en_note: "Dot Padded" },
    DatePreset { code: "yyyy\"年\"m\"月\"d\"日\"", group: 1, zh_note: "中文长日期", en_note: "Chinese Date" },
    DatePreset { code: "yyyy\"年\"mm\"月\"dd\"日\"", group: 1, zh_note: "中文补零日期", en_note: "Chinese Padded" },
    DatePreset { code: "yyyy\"年\"m\"月\"", group: 1, zh_note: "中文年月", en_note: "Chinese Year-Month" },
    DatePreset { code: "m\"月\"d\"日\"", group: 1, zh_note: "中文月日", en_note: "Chinese Month-Day" },
    DatePreset { code: "yyyy\"年\"m\"月\"d\"日\" aaaa", group: 1, zh_note: "中文日期含星期", en_note: "Chinese Date + Weekday" },
    DatePreset { code: "yyyy-mm-dd aaa", group: 1, zh_note: "ISO 日期含周几", en_note: "ISO + Short Weekday" },
    DatePreset { code: "yyyy-mm-dd aaaa", group: 1, zh_note: "ISO 日期含星期", en_note: "ISO + Full Weekday" },
    DatePreset { code: "[DBNum1]yyyy\"年\"m\"月\"d\"日\"", group: 1, zh_note: "中文小写日期", en_note: "Chinese Numeral Date" },
    DatePreset { code: "[DBNum1]yyyy\"年\"m\"月\"", group: 1, zh_note: "中文小写年月", en_note: "Chinese Numeral YM" },
    DatePreset { code: "mm-dd", group: 1, zh_note: "简短月日", en_note: "Short Month-Day" },
    DatePreset { code: "yyyy-mm", group: 1, zh_note: "简短年月", en_note: "Short Year-Month" },
    // 2. 国际格式
    DatePreset { code: "yy-m-d", group: 2, zh_note: "两位年份", en_note: "2-Digit Year" },
    DatePreset { code: "m/d/yyyy", group: 2, zh_note: "美式月/日/年", en_note: "US M/D/YYYY" },
    DatePreset { code: "d-mmm-yy", group: 2, zh_note: "英文短日期", en_note: "D-MMM-YY" },
    DatePreset { code: "d-mmm-yyyy", group: 2, zh_note: "英文四位年", en_note: "D-MMM-YYYY" },
    DatePreset { code: "mmm-yy", group: 2, zh_note: "英文月-年", en_note: "MMM-YY" },
    DatePreset { code: "mmmm d, yyyy", group: 2, zh_note: "英文长日期", en_note: "Long English Date" },
    // 3. 日期 + 时间
    DatePreset { code: "yyyy-mm-dd hh:mm", group: 3, zh_note: "日期 + 时分", en_note: "Date + HH:MM" },
    DatePreset { code: "yyyy-mm-dd hh:mm:ss", group: 3, zh_note: "日期 + 时分秒", en_note: "Date + HH:MM:SS" },
    DatePreset { code: "yyyy/m/d h:mm AM/PM", group: 3, zh_note: "12 小时制日期时间", en_note: "12-Hour DateTime" },
    DatePreset { code: "yyyy\"年\"m\"月\"d\"日\" h\"时\"mm\"分\"", group: 3, zh_note: "中文日期时间", en_note: "Chinese DateTime" },
];

#[derive(Clone, Copy, Debug)]
pub struct TimePreset {
    pub code: &'static str,
    pub zh_note: &'static str,
    pub en_note: &'static str,
}

pub const TIME_PRESETS: &[TimePreset] = &[
    TimePreset { code: "hh:mm", zh_note: "24 小时制 时:分", en_note: "24-Hour HH:MM" },
    TimePreset { code: "hh:mm:ss", zh_note: "24 小时制 时:分:秒", en_note: "24-Hour HH:MM:SS" },
    TimePreset { code: "h:mm", zh_note: "简写 时:分", en_note: "Short H:MM" },
    TimePreset { code: "h:mm:ss", zh_note: "简写 时:分:秒", en_note: "Short H:MM:SS" },
    TimePreset { code: "mm:ss", zh_note: "分:秒", en_note: "MM:SS" },
    TimePreset { code: "mm:ss.0", zh_note: "分:秒.十分之一秒", en_note: "MM:SS.0" },
    TimePreset { code: "hh:mm:ss.000", zh_note: "精确到毫秒", en_note: "Milliseconds" },
    TimePreset { code: "h:mm AM/PM", zh_note: "12 小时制 AM/PM", en_note: "12-Hour AM/PM" },
    TimePreset { code: "h:mm:ss AM/PM", zh_note: "12 小时制含秒", en_note: "12-Hour with Seconds" },
    TimePreset { code: "上午/下午 h:mm", zh_note: "中文 上午/下午", en_note: "Chinese AM/PM" },
    TimePreset { code: "上午/下午h\"时\"mm\"分\"", zh_note: "中文 12 小时制", en_note: "Chinese 12-Hour" },
    TimePreset { code: "上午/下午h\"时\"mm\"分\"ss\"秒\"", zh_note: "中文 12 小时制含秒", en_note: "Chinese 12-Hour Full" },
    TimePreset { code: "h\"时\"mm\"分\"", zh_note: "中文 时分", en_note: "Chinese H-M" },
    TimePreset { code: "h\"时\"mm\"分\"ss\"秒\"", zh_note: "中文 时分秒", en_note: "Chinese H-M-S" },
    TimePreset { code: "[h]:mm:ss", zh_note: "累计时长（超过 24 小时）", en_note: "Elapsed Hours [h]:mm:ss" },
    TimePreset { code: "[h]:mm", zh_note: "累计工时（小时:分）", en_note: "Elapsed Hours [h]:mm" },
    TimePreset { code: "[m]:ss", zh_note: "累计分钟:秒", en_note: "Elapsed Minutes [m]:ss" },
];

#[derive(Clone, Copy, Debug)]
pub struct FractionPreset {
    pub code: &'static str,
    pub zh_label: &'static str,
    pub en_label: &'static str,
}

pub const FRACTION_PRESETS: &[FractionPreset] = &[
    FractionPreset { code: "# ?/?", zh_label: "分母为一位数 (1/4)", en_label: "Up to one digit (1/4)" },
    FractionPreset { code: "# ??/??", zh_label: "分母为两位数 (21/25)", en_label: "Up to two digits (21/25)" },
    FractionPreset { code: "# ???/???", zh_label: "分母为三位数 (312/943)", en_label: "Up to three digits (312/943)" },
    FractionPreset { code: "# ?/2", zh_label: "以 2 为分母 (1/2)", en_label: "As halves (1/2)" },
    FractionPreset { code: "# ?/4", zh_label: "以 4 为分母 (2/4)", en_label: "As quarters (2/4)" },
    FractionPreset { code: "# ?/8", zh_label: "以 8 为分母 (4/8)", en_label: "As eighths (4/8)" },
    FractionPreset { code: "# ??/16", zh_label: "以 16 为分母 (8/16)", en_label: "As sixteenths (8/16)" },
    FractionPreset { code: "# ?/10", zh_label: "以 10 为分母 (3/10)", en_label: "As tenths (3/10)" },
    FractionPreset { code: "# ??/100", zh_label: "以 100 为分母 (30/100)", en_label: "As hundredths (30/100)" },
];

#[derive(Clone, Copy, Debug)]
pub struct SpecialOption {
    pub code: &'static str,
    pub zh_label: &'static str,
    pub en_label: &'static str,
    pub ribbon_zh: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct SpecialGroup {
    pub zh_label: &'static str,
    pub en_label: &'static str,
    pub desc_zh: &'static str,
    pub desc_en: &'static str,
    pub default_sub: usize,
    pub options: &'static [SpecialOption],
}

pub const SPECIAL_UNIT_GROUP_IDX: usize = 5;

pub const SPECIAL_GROUPS: &[SpecialGroup] = &[
    SpecialGroup {
        zh_label: "邮政编码",
        en_label: "Postal Code",
        desc_zh: "按 6 位邮政编码补齐前导零，底层仍保留数值。",
        desc_en: "Zero-pads numbers to 6-digit postal codes while keeping numeric values.",
        default_sub: 0,
        options: &[SpecialOption {
            code: "000000",
            zh_label: "6 位邮政编码",
            en_label: "6-Digit Postal Code",
            ribbon_zh: "邮政编码",
        }],
    },
    SpecialGroup {
        zh_label: "中文小写数字",
        en_label: "Chinese Lowercase",
        desc_zh: "将数值显示为中文小写汉字（如 一万二千三百四十五）。",
        desc_en: "Displays numbers in Chinese lowercase numerals.",
        default_sub: 0,
        options: &[
            SpecialOption {
                code: "[DBNum1]G/通用格式",
                zh_label: "位权小写（一万二千三百）",
                en_label: "Place-Value Lowercase",
                ribbon_zh: "中文小写数字",
            },
            SpecialOption {
                code: "[DBNum1]0",
                zh_label: "逐位小写（一二三〇〇）",
                en_label: "Digit-by-Digit Lowercase",
                ribbon_zh: "中文小写(逐位)",
            },
        ],
    },
    SpecialGroup {
        zh_label: "中文大写数字",
        en_label: "Chinese Uppercase",
        desc_zh: "将数值显示为带位权的中文财务大写数字（如 壹万贰仟叁佰肆拾伍）。",
        desc_en: "Displays numbers in traditional Chinese uppercase numerals.",
        default_sub: 0,
        options: &[SpecialOption {
            code: "[DBNum2]G/通用格式",
            zh_label: "位权大写（壹万贰仟叁佰）",
            en_label: "Place-Value Uppercase",
            ribbon_zh: "中文大写数字",
        }],
    },
    SpecialGroup {
        zh_label: "中文大写数字2",
        en_label: "Chinese Uppercase 2",
        desc_zh: "逐位大写汉字（不带拾佰仟万）或大写金额元，适合票据编号与合同大写。",
        desc_en: "Digit-by-digit Chinese uppercase numerals or uppercase Yuan amounts.",
        default_sub: 0,
        options: &[
            SpecialOption {
                code: "[DBNum2]0",
                zh_label: "逐位大写（壹贰叁肆伍）",
                en_label: "Digit-by-Digit Uppercase",
                ribbon_zh: "中文大写数字2",
            },
            SpecialOption {
                code: "[DBNum2]G/通用格式\"元\"",
                zh_label: "大写金额（壹万贰仟叁佰元）",
                en_label: "Uppercase + Yuan",
                ribbon_zh: "中文大写(元)",
            },
        ],
    },
    SpecialGroup {
        zh_label: "人民币大写",
        en_label: "RMB Uppercase",
        desc_zh: "按中国财务票据规范自动转换元、角、分与整，不改变底层数值。",
        desc_en: "Formats numbers in standard Chinese financial RMB uppercase.",
        default_sub: 0,
        options: &[SpecialOption {
            code: "[DBNum2][$¥-804]#,##0.00",
            zh_label: "人民币大写（元角分整）",
            en_label: "Financial RMB Uppercase",
            ribbon_zh: "人民币大写",
        }],
    },
    SpecialGroup {
        zh_label: "单位：万元",
        en_label: "Units: 10K / 100M",
        desc_zh: "只缩放显示单位，不改变单元格真实数值，求和与公式计算保持精确，完全兼容 Excel/WPS。",
        desc_en: "Scales display to Wan/Million/Yi units without changing underlying numeric values.",
        default_sub: 4, // 万元
        options: &[
            // WPS 原生 8 项（完全一致顺序与标准代码）
            SpecialOption { code: "0!.0,\"万\"", zh_label: "万", en_label: "10K (万)", ribbon_zh: "单位：万" },
            SpecialOption { code: "0.00,,\"百万\"", zh_label: "百万", en_label: "Million (百万)", ribbon_zh: "单位：百万" },
            SpecialOption { code: "0!.0,,\"千万\"", zh_label: "千万", en_label: "10M (千万)", ribbon_zh: "单位：千万" },
            SpecialOption { code: "0!.00,,\"亿\"", zh_label: "亿", en_label: "100M (亿)", ribbon_zh: "单位：亿" },
            SpecialOption { code: "0!.0,\"万元\"", zh_label: "万元", en_label: "10K Yuan (万元)", ribbon_zh: "单位：万元" },
            SpecialOption { code: "0.00,,\"百万元\"", zh_label: "百万元", en_label: "Million Yuan (百万元)", ribbon_zh: "单位：百万元" },
            SpecialOption { code: "0!.0,,\"千万元\"", zh_label: "千万元", en_label: "10M Yuan (千万元)", ribbon_zh: "单位：千万元" },
            SpecialOption { code: "0!.00,,\"亿元\"", zh_label: "亿元", en_label: "100M Yuan (亿元)", ribbon_zh: "单位：亿元" },
            // 超越 WPS 的财务高频单位
            SpecialOption { code: "#,##0.00,\"千\"", zh_label: "千（千分位）", en_label: "Thousand (千)", ribbon_zh: "单位：千" },
            SpecialOption { code: "#,##0.00,\"千元\"", zh_label: "千元（财报常用）", en_label: "Thousand Yuan (千元)", ribbon_zh: "单位：千元" },
            SpecialOption { code: "0!.00,\"十万\"", zh_label: "十万", en_label: "100K (十万)", ribbon_zh: "单位：十万" },
            SpecialOption { code: "0!.00,\"十万元\"", zh_label: "十万元", en_label: "100K Yuan (十万元)", ribbon_zh: "单位：十万元" },
            SpecialOption { code: "#,##0.00,,,\"十亿\"", zh_label: "十亿", en_label: "Billion (十亿)", ribbon_zh: "单位：十亿" },
            SpecialOption { code: "#,##0.00,,,\"十亿元\"", zh_label: "十亿元", en_label: "Billion Yuan (十亿元)", ribbon_zh: "单位：十亿元" },
            SpecialOption {
                code: "[>=100000000]0!.00,,\"亿元\";[>=10000]0!.0,\"万元\";#,##0.00\"元\"",
                zh_label: "自适应（自动万/亿）",
                en_label: "Auto Scale (万/亿)",
                ribbon_zh: "自适应单位",
            },
        ],
    },
    SpecialGroup {
        zh_label: "正负号",
        en_label: "Plus / Minus Signs",
        desc_zh: "为正数显式加上「+」号，可选红涨绿跌 / 绿涨红跌着色，适合同比环比与涨跌幅报表。",
        desc_en: "Explicitly prefixes positive values with '+', with optional red/green gain-loss colors.",
        default_sub: 0,
        options: &[
            SpecialOption { code: "+0;-0;0", zh_label: "整数正负号 (+12 / -12)", en_label: "Signed Integer (+0;-0;0)", ribbon_zh: "正负号" },
            SpecialOption { code: "+0.00;-0.00;0.00", zh_label: "两位小数正负号 (+12.34)", en_label: "Signed 2 Decimals", ribbon_zh: "正负号(小数)" },
            SpecialOption { code: "+#,##0.00;-#,##0.00;0.00", zh_label: "千分位正负号 (+1,234.56)", en_label: "Signed Thousands", ribbon_zh: "正负号(千分位)" },
            SpecialOption { code: "[Red]+#,##0.00;[Color10]-#,##0.00;0.00", zh_label: "红涨绿跌（数值）", en_label: "Red+ / Green- (Number)", ribbon_zh: "红涨绿跌" },
            SpecialOption { code: "[Color10]+#,##0.00;[Red]-#,##0.00;0.00", zh_label: "绿涨红跌（数值）", en_label: "Green+ / Red- (Number)", ribbon_zh: "绿涨红跌" },
            SpecialOption { code: "[Red]+0.00%;[Color10]-0.00%;0.00%", zh_label: "红涨绿跌（涨跌幅 %）", en_label: "Red+ / Green- (%)", ribbon_zh: "红涨绿跌(%)" },
            SpecialOption { code: "[Color10]+0.00%;[Red]-0.00%;0.00%", zh_label: "绿涨红跌（涨跌幅 %）", en_label: "Green+ / Red- (%)", ribbon_zh: "绿涨红跌(%)" },
        ],
    },
    SpecialGroup {
        zh_label: "电话 / 号码",
        en_label: "Phone & Card Masks",
        desc_zh: "按常见手机号、座机或银行卡位数分段显示，方便核对且不改动原始数字。",
        desc_en: "Formats numbers with phone, landline, bank card grouping, or full-width digits.",
        default_sub: 0,
        options: &[
            SpecialOption { code: "000-0000-0000", zh_label: "手机号码 (138-0013-8000)", en_label: "Mobile (3-4-4)", ribbon_zh: "手机号码" },
            SpecialOption { code: "000 0000 0000", zh_label: "手机号码空格 (138 0013 8000)", en_label: "Mobile Spaces", ribbon_zh: "手机号码" },
            SpecialOption { code: "(0000) 0000-0000", zh_label: "固定电话 ((0010) 8888-6666)", en_label: "Landline", ribbon_zh: "固定电话" },
            SpecialOption { code: "0000 0000 0000 0000", zh_label: "银行卡 / 账号 (4位分组)", en_label: "Card / Account (4-4-4-4)", ribbon_zh: "银行卡号" },
            SpecialOption { code: "[DBNum3]G/通用格式", zh_label: "全角数字（１万２千）", en_label: "Full-Width Numerals", ribbon_zh: "全角数字" },
        ],
    },
    SpecialGroup {
        zh_label: "财务快捷",
        en_label: "Finance Shortcuts",
        desc_zh: "财务报表常用的零值横线、零值隐藏、千分比与完全隐藏单元格显示格式。",
        desc_en: "Common financial report shortcuts: dash zeros, hide zeros, per-mille, or hide display.",
        default_sub: 0,
        options: &[
            SpecialOption { code: "#,##0.00;-#,##0.00;\"-\"", zh_label: "零值显示横线 (-)", en_label: "Display Zero as Dash (-)", ribbon_zh: "零值横线" },
            SpecialOption { code: "#,##0.00;-#,##0.00;\"\"", zh_label: "隐藏零值（空白）", en_label: "Hide Zero Values", ribbon_zh: "隐藏零值" },
            SpecialOption { code: "0.00‰", zh_label: "千分比 (‰)", en_label: "Per-Mille (‰)", ribbon_zh: "千分比" },
            SpecialOption { code: ";;;", zh_label: "隐藏全部显示内容 (;;;)", en_label: "Hide Cell Display (;;;)", ribbon_zh: "隐藏内容" },
        ],
    },
];

#[derive(Clone, Copy, Debug)]
pub struct CustomTemplate {
    pub code: &'static str,
    pub zh_label: &'static str,
    pub en_label: &'static str,
}

pub const CUSTOM_TEMPLATES: &[CustomTemplate] = &[
    CustomTemplate { code: "G/通用格式", zh_label: "常规", en_label: "General" },
    CustomTemplate { code: "0", zh_label: "整数", en_label: "Integer" },
    CustomTemplate { code: "0.00", zh_label: "两位小数", en_label: "2 Decimals" },
    CustomTemplate { code: "#,##0", zh_label: "千分位整数", en_label: "Thousands Integer" },
    CustomTemplate { code: "#,##0.00", zh_label: "千分位两位小数", en_label: "Thousands 2 Decimals" },
    CustomTemplate { code: "#,##0;(#,##0)", zh_label: "负数括号", en_label: "Negative in Parentheses" },
    CustomTemplate { code: "#,##0;[Red]-#,##0", zh_label: "红色负数", en_label: "Red Negative" },
    CustomTemplate { code: "#,##0.00;[Red](#,##0.00)", zh_label: "红色括号负数", en_label: "Red Parentheses Negative" },
    CustomTemplate { code: "#,##0.00;-#,##0.00;\"-\"", zh_label: "零值显示横线", en_label: "Zero as Dash" },
    CustomTemplate { code: "#,##0.00;-#,##0.00;\"\"", zh_label: "隐藏零值", en_label: "Hide Zeros" },
    CustomTemplate { code: "¥#,##0.00;¥-#,##0.00", zh_label: "人民币货币", en_label: "CNY Currency" },
    CustomTemplate { code: "¥#,##0.00;[Red]¥-#,##0.00", zh_label: "人民币红负", en_label: "CNY Red Negative" },
    CustomTemplate { code: "$#,##0.00;[Red]($#,##0.00)", zh_label: "美元财务格式", en_label: "USD Financial" },
    CustomTemplate { code: "_ ¥* #,##0.00_ ;_ ¥* -#,##0.00_ ;_ ¥* \"-\"??_ ;_ @_ ", zh_label: "人民币会计专用", en_label: "CNY Accounting" },
    CustomTemplate { code: "0%", zh_label: "整数百分比", en_label: "Integer Percent" },
    CustomTemplate { code: "0.00%", zh_label: "两位小数百分比", en_label: "2-Decimal Percent" },
    CustomTemplate { code: "0.00‰", zh_label: "千分比", en_label: "Per-Mille" },
    CustomTemplate { code: "0.00E+00", zh_label: "科学记数", en_label: "Scientific" },
    CustomTemplate { code: "##0.00E+0", zh_label: "工程计数法", en_label: "Engineering" },
    CustomTemplate { code: "# ?/?", zh_label: "一位分母分数", en_label: "Fraction 1-Digit" },
    CustomTemplate { code: "# ??/??", zh_label: "两位分母分数", en_label: "Fraction 2-Digit" },
    CustomTemplate { code: "0!.0,\"万元\"", zh_label: "万元显示", en_label: "Wan Yuan (10K)" },
    CustomTemplate { code: "0.00,,\"百万元\"", zh_label: "百万元显示", en_label: "Million Yuan" },
    CustomTemplate { code: "0!.0,,\"千万元\"", zh_label: "千万元显示", en_label: "10M Yuan" },
    CustomTemplate { code: "0!.00,,\"亿元\"", zh_label: "亿元显示", en_label: "Yi Yuan (100M)" },
    CustomTemplate { code: "#,##0.00,\"千元\"", zh_label: "千元财报单位", en_label: "Thousand Yuan" },
    CustomTemplate { code: "[>=100000000]0!.00,,\"亿元\";[>=10000]0!.0,\"万元\";#,##0.00\"元\"", zh_label: "自适应万/亿元", en_label: "Auto Wan/Yi" },
    CustomTemplate { code: "+#,##0.00;-#,##0.00;0.00", zh_label: "显式正负号", en_label: "Explicit Sign" },
    CustomTemplate { code: "[Red]+#,##0.00;[Color10]-#,##0.00;0.00", zh_label: "红涨绿跌数值", en_label: "Red+ / Green-" },
    CustomTemplate { code: "[Red]+0.00%;[Color10]-0.00%;0.00%", zh_label: "红涨绿跌百分比", en_label: "Red+ / Green- %" },
    CustomTemplate { code: "000000", zh_label: "6 位补零编号/邮编", en_label: "6-Digit Zero Pad" },
    CustomTemplate { code: "000-0000-0000", zh_label: "手机号分段", en_label: "Phone Mask" },
    CustomTemplate { code: "[DBNum2][$¥-804]#,##0.00", zh_label: "人民币大写", en_label: "RMB Uppercase" },
    CustomTemplate { code: "yyyy-mm-dd", zh_label: "ISO 日期", en_label: "ISO Date" },
    CustomTemplate { code: "yyyy\"年\"m\"月\"d\"日\"", zh_label: "中文日期", en_label: "Chinese Date" },
    CustomTemplate { code: "yyyy-mm-dd hh:mm:ss", zh_label: "日期时间", en_label: "Date Time" },
    CustomTemplate { code: "[h]:mm:ss", zh_label: "累计工时", en_label: "Elapsed Hours" },
    CustomTemplate { code: "\"合计：\"#,##0.00\"元\"", zh_label: "带前后缀文本", en_label: "Prefix & Suffix" },
    CustomTemplate { code: "@", zh_label: "纯文本", en_label: "Text" },
    CustomTemplate { code: ";;;", zh_label: "隐藏单元格显示", en_label: "Hide Display" },
];

/// 自定义格式页签的一键插入语法令牌：`(插入文本, 中文提示, 英文提示)`。
pub const CUSTOM_TOKENS: &[(&str, &str, &str)] = &[
    ("#,##0", "千分位整数", "Thousands"),
    (".00", "两位小数", "2 Decimals"),
    ("%", "百分比", "Percent"),
    ("‰", "千分比", "Per-mille"),
    ("\"万元\"", "万元后缀", "10K suffix"),
    ("\"亿元\"", "亿元后缀", "100M suffix"),
    ("[Red]", "红色", "Red"),
    ("[Color10]", "深绿色", "Dark Green"),
    ("[Blue]", "蓝色", "Blue"),
    ("[>=10000]", "条件区间", "Condition"),
    (";", "分段符", "Section sep"),
    ("@", "文本占位", "Text slot"),
];

/// 将 Excel/WPS 写盘的转义小数点与纯中文单位引号归一化，用于「特殊」格式与 Ribbon 标签识别（不改动原格式串）。
/// 例如：`0\.0,"万元"`、`0"."0,"万元"`、`0\.0,万元`、`[$-804]0\.0,"万元"` 均归一化为 `0!.0,万元`。
fn canonical_special_code(fmt: &str) -> String {
    let mut s = fmt.trim();
    while let Some(rest) = s.strip_prefix("[$") {
        let Some(close) = rest.find(']') else {
            break;
        };
        let inner = &rest[..close];
        if inner.starts_with('-') {
            s = rest[close + 1..].trim_start();
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' | '!' => {
                if let Some(c2) = chars.next() {
                    if c2 == '.' {
                        out.push_str("!.");
                    } else {
                        out.push(c);
                        out.push(c2);
                    }
                }
            }
            '"' => {
                let mut quoted = String::new();
                let mut closed = false;
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        closed = true;
                        break;
                    }
                    quoted.push(c2);
                }
                if closed && quoted == "." {
                    out.push_str("!.");
                } else if closed && !quoted.is_empty() && quoted.chars().all(|ch| !ch.is_ascii()) {
                    out.push_str(&quoted);
                } else {
                    out.push('"');
                    out.push_str(&quoted);
                    if closed {
                        out.push('"');
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn match_special_table_exact_or_canonical(t: &str) -> Option<(usize, usize)> {
    for (gi, grp) in SPECIAL_GROUPS.iter().enumerate() {
        for (si, opt) in grp.options.iter().enumerate() {
            if opt.code == t {
                return Some((gi, si));
            }
        }
    }
    let canon = canonical_special_code(t);
    for (gi, grp) in SPECIAL_GROUPS.iter().enumerate() {
        for (si, opt) in grp.options.iter().enumerate() {
            if canonical_special_code(opt.code) == canon {
                return Some((gi, si));
            }
        }
    }
    None
}

/// 按格式代码匹配「特殊」分类的 `(group_idx, sub_idx)`。
pub fn match_special_format(fmt: &str) -> Option<(usize, usize)> {
    let t = fmt.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(hit) = match_special_table_exact_or_canonical(t) {
        return Some(hit);
    }
    // 兼容历史/Excel 变体写法
    let low = t.to_ascii_lowercase();
    if low.contains("[dbnum2]") {
        if t.contains('¥') || t.contains('￥') || low.contains("rmb") {
            return Some((4, 0));
        }
        if low.ends_with('0') && !low.contains("general") && !low.contains("通用") {
            return Some((3, 0));
        }
        return Some((2, 0));
    }
    if low.contains("[dbnum1]") {
        if low.ends_with('0') && !low.contains("general") && !low.contains("通用") {
            return Some((1, 1));
        }
        return Some((1, 0));
    }
    if low.contains("[dbnum3]") {
        return Some((7, 4));
    }
    None
}

/// 仅供「特殊」分类直接回显的格式判断（排除可在「数值」或「百分比」分类里直接调小数位的格式）。
pub fn is_primary_special_format(fmt: &str) -> bool {
    let t = fmt.trim();
    if matches!(
        t,
        "#,##0.00;-#,##0.00;\"-\""
            | "#,##0.00;-#,##0.00;\"\""
            | "[Red]+0.00%;[Color10]-0.00%;0.00%"
            | "[Color10]+0.00%;[Red]-0.00%;0.00%"
    ) {
        return false;
    }
    match_special_format(t).is_some()
}

/// 构造「数值」分类格式串：
/// - `dec`: 小数位数 `0..=15`
/// - `sep`: 千分位分隔符 `,`
/// - `neg`: `0 = -x`，`1 = [Red]-x`，`2 = (x)`，`3 = [Red](x)`，`4 = [Red]x`
/// - `zero_mode`: `0 = 默认(0)`，`1 = 横线("-")`，`2 = 隐藏("")`
pub fn build_number_format(dec: u8, sep: bool, neg: u8, zero_mode: u8) -> String {
    let dec = dec.min(15) as usize;
    let int_part = if sep { "#,##0" } else { "0" };
    let base = if dec == 0 {
        int_part.to_string()
    } else {
        format!("{int_part}.{}", "0".repeat(dec))
    };
    let neg_sec = match neg {
        1 => format!("[Red]-{base}"),
        2 => format!("({base})"),
        3 => format!("[Red]({base})"),
        4 => format!("[Red]{base}"),
        _ => format!("-{base}"),
    };
    match zero_mode {
        1 => format!("{base};{neg_sec};\"-\""),
        2 => format!("{base};{neg_sec};\"\""),
        _ => match neg {
            0 => base,
            _ => format!("{base};{neg_sec}"),
        },
    }
}

/// 构造「百分比」分类格式串：
/// - `style`: `0 = 常规`, `1 = 正负号`, `2 = 红涨绿跌`, `3 = 绿涨红跌`
pub fn build_percent_format(dec: u8, sep: bool, style: u8) -> String {
    let dec = dec.min(15) as usize;
    let int_part = if sep { "#,##0" } else { "0" };
    let base = if dec == 0 {
        format!("{int_part}%")
    } else {
        format!("{int_part}.{}%", "0".repeat(dec))
    };
    match style {
        1 => format!("+{base};-{base};{base}"),
        2 => format!("[Red]+{base};[Color10]-{base};{base}"),
        3 => format!("[Color10]+{base};[Red]-{base};{base}"),
        _ => base,
    }
}

/// 构造「科学记数」分类格式串（支持标准科学记数与工程计数法）。
pub fn build_scientific_format(dec: u8, engineering: bool) -> String {
    let dec = dec.min(15) as usize;
    let zeros = if dec == 0 {
        String::new()
    } else {
        format!(".{}", "0".repeat(dec))
    };
    if engineering {
        format!("##0{zeros}E+0")
    } else {
        format!("0{zeros}E+00")
    }
}

/// 查找预置特殊格式对应的简明中文 Ribbon 标签。
pub fn special_ribbon_label(fmt: &str) -> Option<&'static str> {
    let t = fmt.trim();
    if t.is_empty() {
        return None;
    }
    let (gi, si) = match_special_table_exact_or_canonical(t)?;
    Some(SPECIAL_GROUPS[gi].options[si].ribbon_zh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::currency::{friendly_format_label, inspect_number_format};
    use crate::model::{Cell, DateSystem, Value, Workbook};
    use crate::style::{
        format_color, format_value, CellStyle, FONT_CHOICES,
    };
    use crate::style_ext::{SimpleFillPattern, PATTERN_STYLES};
    use std::collections::HashSet;

    #[test]
    fn wps_unit_scaling_and_bang_escape_formats() {
        // 1) WPS 原生 8 项单位格式 + 超越 WPS 的 7 项财务高频单位
        let cases: &[(&str, f64, &str)] = &[
            ("0!.0,\"万\"", 123_456.0, "12.3万"),
            ("0!.0,\"万\"", -123_456.0, "-12.3万"),
            ("0!.0,\"万\"", -100.0, "0.0万"),
            ("0!.0,\"万元\"", 123_456.0, "12.3万元"),
            ("0!.0,\"万元\"", -123_456.0, "-12.3万元"),
            ("0!.0,\"万元\"", -100.0, "0.0万元"),
            ("0.00,,\"百万\"", 12_345_678.0, "12.35百万"),
            ("0.00,,\"百万元\"", 12_345_678.0, "12.35百万元"),
            ("0!.0,,\"千万\"", 123_456_789.0, "12.3千万"),
            ("0!.0,,\"千万元\"", 123_456_789.0, "12.3千万元"),
            ("0!.00,,\"亿\"", 1_000_000.0, "0.01亿"),
            ("0!.00,,\"亿\"", 123_456_789.0, "1.23亿"),
            // 精确对标 WPS 截图：1,000,000 在「单位：万元 -> 亿元」下显示 "0.01亿元"
            ("0!.00,,\"亿元\"", 1_000_000.0, "0.01亿元"),
            ("0!.00,,\"亿元\"", 123_456_789.0, "1.23亿元"),
            ("0!.00,,\"亿元\"", -1_000_000.0, "-0.01亿元"),
            ("0!.00,,\"亿元\"", -100_000.0, "0.00亿元"),
            ("#,##0.00,\"千\"", 1_234_567.89, "1,234.57千"),
            ("#,##0.00,\"千元\"", 1_234_567.89, "1,234.57千元"),
            ("0!.00,\"十万\"", 123_456.0, "1.23十万"),
            ("0!.00,\"十万元\"", 123_456.0, "1.23十万元"),
            ("#,##0.00,,,\"十亿\"", 1_234_567_890.0, "1.23十亿"),
            ("#,##0.00,,,\"十亿元\"", 1_234_567_890.0, "1.23十亿元"),
            (
                "[>=100000000]0!.00,,\"亿元\";[>=10000]0!.0,\"万元\";#,##0.00\"元\"",
                250_000_000.0,
                "2.50亿元",
            ),
            (
                "[>=100000000]0!.00,,\"亿元\";[>=10000]0!.0,\"万元\";#,##0.00\"元\"",
                85_000.0,
                "8.5万元",
            ),
            (
                "[>=100000000]0!.00,,\"亿元\";[>=10000]0!.0,\"万元\";#,##0.00\"元\"",
                950.5,
                "950.50元",
            ),
            // 2) Excel/WPS .xlsx 实际落盘写法（`\.` / `"."` / 无引号单位 / `[$-804]` / 精确半入与千分位掩码）
            ("0\\.0,\"万元\"", 75_400.0, "7.5万元"),
            ("0\\.0,\"万元\"", 271_464.0, "27.1万元"),
            ("0\\.0,\"万元\"", 75_500.0, "7.6万元"),
            ("0\".\"0,\"万元\"", 75_400.0, "7.5万元"),
            ("0\".\"0,\"万元\"", 271_464.0, "27.1万元"),
            ("0!.0,\"万元\"", 75_400.0, "7.5万元"),
            ("0\\.0,万元", 75_400.0, "7.5万元"),
            ("[$-804]0\\.0,\"万元\"", 75_400.0, "7.5万元"),
            ("0\\.00,,\"亿元\"", 1_500_000.0, "0.02亿元"),
            ("0!.00,,\"亿元\"", 1_500_000.0, "0.02亿元"),
            // 千分位 + 转义小数点 + 缩放逗号
            ("#,##0!.0,\"万元\"", 0.0, "0.0万元"),
            ("#,##0!.0,\"万元\"", 5_000.0, "0.5万元"),
            ("#,##0!.0,\"万元\"", 75_400.0, "7.5万元"),
            ("#,##0\\.0,\"万元\"", 271_464.0, "27.1万元"),
            ("#,##0\".\"0,\"万元\"", 1_234_567.0, "123.5万元"),
            ("#,##0!.0,\"万元\"", 12_345_678.0, "1,234.6万元"),
            ("#,##0\\.0,\"万元\"", 123_456_789.0, "12,345.7万元"),
            ("¥#,##0!.0,\"万元\"", 12_345_678.0, "¥1,234.6万元"),
            ("#,##0!.00,,\"亿元\"", 1_000_000.0, "0.01亿元"),
            ("#,##0\\.00,,\"亿元\"", 1_500_000.0, "0.02亿元"),
            ("#,##0!.00,,\"亿元\"", 123_456_789_000.0, "1,234.57亿元"),
            // 两位小数万元常见自定义写法（双逗号百分号换行 / 四位转义换行 / 四位转义小数）
            ("0.00,,\"万元\"\n%", 75_400.0, "7.54万元\n%"),
            ("0.00,,\"万元\"\n%", 271_464.0, "27.15万元\n%"),
            ("0!.00\"万元\"\n00", 75_400.0, "7.54万元\n00"),
            ("#,##0!.00\"万元\"\n00", 12_345_678.0, "1,234.56万元\n78"),
            ("0!.0000\"万元\"", 75_400.0, "7.5400万元"),
        ];
        for &(fmt, num, expected) in cases {
            let actual = format_value(&Value::Number(num), fmt);
            assert_eq!(actual, expected, "fmt={fmt} num={num}");
        }

        // 3) Excel/WPS 写盘变体应正确回显到「特殊 -> 单位：万元」与 Ribbon 标签
        for variant in [
            "0\\.0,\"万元\"",
            "0\".\"0,\"万元\"",
            "0\\.0,万元",
            "[$-804]0\\.0,\"万元\"",
        ] {
            assert_eq!(match_special_format(variant), Some((5, 4)), "variant={variant}");
            assert_eq!(special_ribbon_label(variant), Some("单位：万元"), "variant={variant}");
            assert_eq!(inspect_number_format(variant).category, 10, "variant={variant}");
        }
        assert_eq!(match_special_format("0\\.00,,\"亿元\""), Some((5, 7)));
        assert_eq!(special_ribbon_label("0\\.00,,\"亿元\""), Some("单位：亿元"));
        assert_eq!(inspect_number_format("0\\.00,,\"亿元\"").category, 10);

        // 非预置自定义缩放格式应归入「自定义」(cat=11)，避免误识别为普通数值或百分比
        for custom in [
            "#,##0!.0,\"万元\"",
            "#,##0\\.0,\"万元\"",
            "0\\.00,\"万元\"",
            "0.00,,\"万元\"\n%",
            "0!.0000\"万元\"",
            "0\"天\"",
        ] {
            assert_eq!(inspect_number_format(custom).category, 11, "custom={custom}");
        }

        // 4) `!` 单字符转义在日期、普通数字与中文常规格式中的行为
        let d_serial = 46113.0; // 2026-04-01
        assert_eq!(
            format_value(&Value::Number(d_serial), "yyyy!年m!月d!日"),
            "2026年4月1日"
        );
        assert_eq!(format_value(&Value::Number(1234.5), "G/通用格式"), "1234.5");
        assert_eq!(inspect_number_format("G/通用格式").category, 0);
        assert_eq!(friendly_format_label("G/通用格式"), "常规");
    }

    #[test]
    fn all_catalog_presets_format_and_inspect_cleanly() {
        // 1) 26 种日期预设全部正确格式化且回显为「日期」(cat=4)，包括 [DBNum1] 中文日期
        assert_eq!(DATE_PRESETS.len(), 26);
        let sample_dt = Value::Number(46113.6048); // 2026-04-01 14:30:55
        for p in DATE_PRESETS {
            let out = format_value(&sample_dt, p.code);
            assert!(!out.is_empty() && out != "###", "date preset failed: {}", p.code);
            let info = inspect_number_format(p.code);
            assert_eq!(info.category, 4, "date preset misclassified: {}", p.code);
        }

        // 2) 17 种时间预设全部正确格式化且回显为「时间」(cat=5)，含累计工时 [h]:mm:ss
        assert_eq!(TIME_PRESETS.len(), 17);
        let elapsed = Value::Number(1.563136574074074); // 37:30:55
        assert_eq!(format_value(&elapsed, "[h]:mm:ss"), "37:30:55");
        for p in TIME_PRESETS {
            let out = format_value(&elapsed, p.code);
            assert!(!out.is_empty() && out != "###", "time preset failed: {}", p.code);
            let info = inspect_number_format(p.code);
            assert_eq!(info.category, 5, "time preset misclassified: {}", p.code);
        }

        // 3) 9 种 Excel/WPS 标准分数
        assert_eq!(FRACTION_PRESETS.len(), 9);
        assert_eq!(format_value(&Value::Number(1.5), "# ?/2").trim(), "1 1/2");
        assert!(format_value(&Value::Number(0.5), "# ??/16").contains("8/16"));
        assert!(format_value(&Value::Number(0.3), "# ??/100").contains("30/100"));
        for p in FRACTION_PRESETS {
            let out = format_value(&Value::Number(1.375), p.code);
            assert!(!out.is_empty() && out != "###", "fraction preset failed: {}", p.code);
            assert_eq!(inspect_number_format(p.code).category, 7, "fraction: {}", p.code);
        }

        // 4) 数值格式构造器：0..15 小数、千分位、5 种负数样式（含红无负号）、3 种零值模式
        for dec in [0u8, 2, 6, 15] {
            for sep in [false, true] {
                for neg in 0..=4u8 {
                    for zero_mode in 0..=2u8 {
                        let fmt = build_number_format(dec, sep, neg, zero_mode);
                        let info = inspect_number_format(&fmt);
                        assert_eq!(info.category, 1, "fmt={fmt}");
                        assert_eq!(info.decimals, dec, "fmt={fmt}");
                        assert_eq!(info.thousands_sep, sep, "fmt={fmt}");
                        assert_eq!(info.neg_style, neg, "fmt={fmt}");
                        assert_eq!(info.zero_mode, zero_mode, "fmt={fmt}");
                        if zero_mode == 1 {
                            assert_eq!(format_value(&Value::Number(0.0), &fmt), "-", "fmt={fmt}");
                        } else if zero_mode == 2 {
                            assert_eq!(format_value(&Value::Number(0.0), &fmt), "", "fmt={fmt}");
                        }
                        if neg == 4 {
                            let neg_txt = format_value(&Value::Number(-12.5), &fmt);
                            let neg_col = format_color(&Value::Number(-12.5), &fmt);
                            assert!(!neg_txt.contains('-'), "neg=4 should omit minus: {neg_txt}");
                            assert!(neg_col.is_some(), "neg=4 should be red: {fmt}");
                        }
                    }
                }
            }
        }

        // 5) 百分比构造器：常规/正负号/红涨绿跌/绿涨红跌
        for dec in [0u8, 2, 15] {
            for sep in [false, true] {
                for style in 0..=3u8 {
                    let fmt = build_percent_format(dec, sep, style);
                    let info = inspect_number_format(&fmt);
                    assert_eq!(info.category, 6, "pct fmt={fmt}");
                    assert_eq!(info.decimals, dec, "pct fmt={fmt}");
                    assert_eq!(info.thousands_sep, sep, "pct fmt={fmt}");
                    assert_eq!(info.pct_style, style, "pct fmt={fmt}");
                    if style == 2 {
                        let pos_t = format_value(&Value::Number(0.1234), &fmt);
                        let pos_c = format_color(&Value::Number(0.1234), &fmt);
                        let neg_t = format_value(&Value::Number(-0.1234), &fmt);
                        let neg_c = format_color(&Value::Number(-0.1234), &fmt);
                        assert!(pos_t.starts_with('+') && pos_c.is_some());
                        assert!(neg_t.starts_with('-') && neg_c.is_some());
                        assert_ne!(pos_c, neg_c);
                    }
                }
            }
        }

        // 6) 科学记数与工程计数法
        for dec in [0u8, 2, 15] {
            for eng in [false, true] {
                let fmt = build_scientific_format(dec, eng);
                let info = inspect_number_format(&fmt);
                assert_eq!(info.category, 8, "sci fmt={fmt}");
                assert_eq!(info.decimals, dec, "sci fmt={fmt}");
                assert_eq!(info.engineering, eng, "sci fmt={fmt}");
                let out = format_value(&Value::Number(12345.67), &fmt);
                assert!(out.contains('E'), "sci out={out} fmt={fmt}");
            }
        }

        // 7) 全部 9 组特殊格式选项与 Ribbon 标签
        assert_eq!(SPECIAL_GROUPS.len(), 9);
        assert_eq!(format_value(&Value::Number(10008.0), "000000"), "010008");
        assert_eq!(format_value(&Value::Number(13_800_138_000.0), "000-0000-0000"), "138-0013-8000");
        assert_eq!(format_value(&Value::Number(0.0123), "0.00‰"), "12.30‰");
        assert_eq!(format_value(&Value::Number(12345.0), ";;;"), "");
        for (gi, grp) in SPECIAL_GROUPS.iter().enumerate() {
            assert!(!grp.options.is_empty());
            assert!(grp.default_sub < grp.options.len());
            for (si, opt) in grp.options.iter().enumerate() {
                assert_eq!(match_special_format(opt.code), Some((gi, si)), "code={}", opt.code);
                assert_eq!(special_ribbon_label(opt.code), Some(opt.ribbon_zh));
                let out = format_value(&Value::Number(123_456.78), opt.code);
                assert_ne!(out, "###", "special code failed: {}", opt.code);
                if is_primary_special_format(opt.code) {
                    assert_eq!(
                        inspect_number_format(opt.code).category,
                        10,
                        "primary special should inspect as cat 10: {}",
                        opt.code
                    );
                }
            }
        }

        // 8) 全部 40 个自定义模板格式化无误，且 21 个内置字体唯一非空
        assert_eq!(CUSTOM_TEMPLATES.len(), 40);
        for tpl in CUSTOM_TEMPLATES {
            let out = format_value(&Value::Number(12345.67), tpl.code);
            assert_ne!(out, "###", "custom template failed: {}", tpl.code);
        }
        assert_eq!(FONT_CHOICES.len(), 21);
        let font_set: HashSet<&str> = FONT_CHOICES.iter().copied().collect();
        assert_eq!(font_set.len(), FONT_CHOICES.len());
    }

    #[test]
    fn simple_fill_pattern_xlsx_fresh_delta_and_biff8_roundtrip() {
        // 1) 17 种 OOXML 非纯色图案完整映射 + BIFF8 fls 编号校验
        assert_eq!(PATTERN_STYLES.len(), 17);
        for (idx, &(ooxml, zh, en, biff_fls)) in PATTERN_STYLES.iter().enumerate() {
            let kind = (idx + 1) as u8;
            assert!(!zh.is_empty() && !en.is_empty());
            assert_eq!(SimpleFillPattern::from_ooxml_name(ooxml), kind);
            let sfp = SimpleFillPattern { kind, fg: [10, 20, 30] };
            assert_eq!(sfp.ooxml_name(), ooxml);
            assert_eq!(sfp.biff_fls(), biff_fls);
        }

        // 2) intern_derived 行为：
        //    - 仅换背景色且保留 fill_pattern（Ctrl+1 图案页）时背景与图案共存；
        //    - 传 SimpleFillPattern::CLEAR（功能区纯色填充 / 「无图案」）时清除旧图案及外部平行图案表。
        let mut wb = Workbook::new_blank();
        wb.date_system = DateSystem::D1900;
        let kind_light_up = SimpleFillPattern::from_ooxml_name("lightUp");
        let kind_gray125 = SimpleFillPattern::from_ooxml_name("gray125");
        let kind_light_grid = SimpleFillPattern::from_ooxml_name("lightGrid");
        let base_pat = SimpleFillPattern { kind: kind_light_up, fg: [68, 114, 196] };
        let s_pat = wb.styles.intern(CellStyle {
            fill: Some([255, 242, 204]),
            fill_pattern: Some(base_pat),
            vert_align: 1, // superscript
            format: "0!.00,,\"亿元\"".into(),
            ..Default::default()
        });
        let s_pat2 = wb.styles.intern(CellStyle {
            fill: None,
            fill_pattern: Some(SimpleFillPattern { kind: kind_gray125, fg: [128, 128, 128] }),
            ..Default::default()
        });
        let s_bg_only = wb.styles.intern_derived(s_pat, CellStyle {
            fill: Some([200, 230, 201]),
            ..wb.styles.get(s_pat).clone()
        });
        assert_eq!(wb.styles.get(s_bg_only).fill, Some([200, 230, 201]));
        assert_eq!(wb.styles.get(s_bg_only).fill_pattern, Some(base_pat));

        let s_solid = wb.styles.intern_derived(s_pat, CellStyle {
            fill: Some([200, 230, 201]),
            fill_pattern: Some(SimpleFillPattern::CLEAR),
            ..wb.styles.get(s_pat).clone()
        });
        assert!(wb.styles.get(s_solid).fill_pattern.is_none());
        assert_eq!(wb.styles.get(s_solid).fill, Some([200, 230, 201]));
        // 对原本无图案的默认样式应用 CLEAR 必须保持严格 no-op（返回原 id）
        assert_eq!(
            wb.styles.intern_derived(0, CellStyle {
                fill_pattern: Some(SimpleFillPattern::CLEAR),
                ..wb.styles.get(0).clone()
            }),
            0
        );

        // serde JSON 协作线格式与 cell_style_hash 校验
        let cs_plain = CellStyle::default();
        let json_plain = serde_json::to_string(&cs_plain).unwrap();
        assert!(!json_plain.contains("fill_pattern"), "None 时必须省略以保持旧版兼容");
        let cs_pat = wb.styles.get(s_pat).clone();
        let json_pat = serde_json::to_string(&cs_pat).unwrap();
        let dec_pat: CellStyle = serde_json::from_str(&json_pat).unwrap();
        assert_eq!(dec_pat.fill_pattern, Some(base_pat));
        assert_ne!(
            crate::sync::cell_style_hash(&cs_plain),
            crate::sync::cell_style_hash(&cs_pat)
        );

        // 3) 新建保存 (.xlsx fresh) -> 重载 -> 修改第三格图案 -> 增量保存 (.xlsx delta) -> 再重载
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(1_000_000.0), formula: None });
            sh.set_style(0, 0, s_pat);
            sh.set(0, 1, Cell { value: Value::Text("网纹".into()), formula: None });
            sh.set_style(0, 1, s_pat2);
        }
        let dir = std::env::temp_dir().join(format!(
            "cellan_fmt_pat_rt_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let xlsx_path = dir.join("pattern_roundtrip.xlsx");
        crate::xlsx::save(&xlsx_path, &wb).expect("fresh save xlsx");

        let mut loaded = crate::xlsx::load(&xlsx_path).expect("load fresh xlsx");
        assert_eq!(loaded.display_cell(0, 0, 0), "0.01亿元");
        let sid0 = loaded.sheet(0).style_of(0, 0);
        assert_eq!(loaded.styles.get(sid0).vert_align, 1);
        let p0 = loaded.styles.effective_pattern_of(sid0).expect("A1 lightUp pattern");
        assert_eq!(p0.kind, "lightUp");
        assert_eq!(p0.fg, Some([68, 114, 196]));
        assert_eq!(p0.bg, Some([255, 242, 204]));

        let sid1 = loaded.sheet(0).style_of(0, 1);
        let p1 = loaded.styles.effective_pattern_of(sid1).expect("B1 gray125 pattern");
        assert_eq!(p1.kind, "gray125");
        assert_eq!(p1.fg, Some([128, 128, 128]));

        // 增量修改 C1 添加 lightGrid 图案并再次保存
        let s_pat3 = loaded.styles.intern(CellStyle {
            fill: Some([252, 228, 214]),
            fill_pattern: Some(SimpleFillPattern { kind: kind_light_grid, fg: [192, 0, 0] }),
            ..Default::default()
        });
        {
            let sh = loaded.sheet_mut(0);
            sh.set(0, 2, Cell { value: Value::Text("增量网格".into()), formula: None });
            sh.set_style(0, 2, s_pat3);
        }
        crate::xlsx::save(&xlsx_path, &loaded).expect("delta save xlsx");

        let reloaded = crate::xlsx::load(&xlsx_path).expect("reload delta xlsx");
        let rp0 = reloaded.styles.effective_pattern_of(reloaded.sheet(0).style_of(0, 0)).unwrap();
        assert_eq!(rp0.kind, "lightUp");
        assert_eq!(rp0.fg, Some([68, 114, 196]));
        assert_eq!(rp0.bg, Some([255, 242, 204]));
        let rp1 = reloaded.styles.effective_pattern_of(reloaded.sheet(0).style_of(0, 1)).unwrap();
        assert_eq!(rp1.kind, "gray125");
        let rp2 = reloaded.styles.effective_pattern_of(reloaded.sheet(0).style_of(0, 2)).unwrap();
        assert_eq!(rp2.kind, "lightGrid");
        assert_eq!(rp2.fg, Some([192, 0, 0]));
        assert_eq!(rp2.bg, Some([252, 228, 214]));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
