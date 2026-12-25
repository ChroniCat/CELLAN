//! 全球币种库（ISO 4217 + Excel `[$符号-区域码]` 兼容）、数字格式代码生成/回显解析、
//! 以及单元格输入自动币种识别。
//!
//! 设计目标：
//! - 单一数据源同时服务 `sheetcore`（输入解析、格式分类、错误检查）与 `app`（`Ctrl+1` 设置单元格格式、
//!   Ribbon 快捷币种下拉、数据透视表数值格式、插入符号对话框）；
//! - 覆盖全部常用金融/外贸币种（置顶）与完整 ISO 4217 全球现行币种（共 160+ 项），支持「符号」与「ISO 三字码」两种展示模式；
//! - 生成的格式串 100% 兼容 Excel / WPS OOXML 标准（`[$符号-LCID]` 与左贴边会计格式 `_ <tok>* #,##0.00_ `）。

use crate::style::is_date_format;

/// 货币格式显示模式：符号式（如 `¥`、`HK$`、`£`、`CHF`）或 ISO 4217 三字码式（如 `CNY`、`HKD`、`GBP`）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CurrencyDisplayMode {
    #[default]
    Symbol,
    IsoCode,
}

/// 单个币种定义（索引 0 固定为「无货币符号」）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CurrencySpec {
    /// ISO 4217 三字母代码（空字符串表示「无货币符号」）。
    pub code: &'static str,
    /// 显示符号（经 Windows `segoeui.ttf` + `msyh.ttc` 核验可清晰渲染）。
    pub symbol: &'static str,
    /// 简体中文名称。
    pub zh_name: &'static str,
    /// 所属国家/地区中文名。
    pub region_zh: &'static str,
    /// 英文名称（支持按英文搜索）。
    pub en_name: &'static str,
    /// Excel / Windows LCID 十六进制区域码（如 `"804"`、`"409"`、`"C04"`）。
    pub lcid: Option<&'static str>,
    /// ISO 4217 常用小数位数（0 / 2 / 3）。
    pub default_decimals: u8,
    /// 货币格式（非会计）下符号与数字之间是否加空格（如 `CHF 1,234.50`、`AED 1,234.50`）。
    pub space_after_symbol: bool,
    /// 是否置顶为常用币种。
    pub common: bool,
    /// 符号模式下是否使用裸符号（仅 CNY->`¥`、USD->`$`、EUR->`€`，与既有格式串和测试保持完全兼容）。
    pub bare_symbol: bool,
}

impl CurrencySpec {
    /// 是否为「无货币符号」项。
    #[inline]
    pub const fn is_none(&self) -> bool {
        self.code.is_empty()
    }

    /// 生成可用于 Excel/CELLAN 数字格式代码的货币标记（不含尾部空格）。
    pub fn format_token(&self, mode: CurrencyDisplayMode) -> String {
        if self.is_none() {
            return String::new();
        }
        match mode {
            CurrencyDisplayMode::Symbol => {
                if self.bare_symbol {
                    self.symbol.to_string()
                } else if let Some(lcid) = self.lcid {
                    format!("[${}-{lcid}]", self.symbol)
                } else {
                    format!("[${}]", self.symbol)
                }
            }
            CurrencyDisplayMode::IsoCode => format!("[${}]", self.code),
        }
    }

    /// 供下拉框/列表展示的简明标题。
    pub fn display_label(&self, mode: CurrencyDisplayMode) -> String {
        if self.is_none() {
            return "无（不显示货币符号）".to_string();
        }
        let head = match mode {
            CurrencyDisplayMode::Symbol => self.symbol,
            CurrencyDisplayMode::IsoCode => self.code,
        };
        if head == self.code {
            format!("{}  {} · {}", self.code, self.zh_name, self.region_zh)
        } else {
            format!(
                "{}  {} ({} · {})",
                head, self.zh_name, self.code, self.region_zh
            )
        }
    }

    /// 供已选状态展示的紧凑标签。
    pub fn short_label(&self, mode: CurrencyDisplayMode) -> String {
        if self.is_none() {
            return "无".to_string();
        }
        match mode {
            CurrencyDisplayMode::Symbol => {
                if self.symbol == self.code {
                    format!("{} {}", self.code, self.zh_name)
                } else {
                    format!("{} {} ({})", self.symbol, self.zh_name, self.code)
                }
            }
            CurrencyDisplayMode::IsoCode => format!("{} {}", self.code, self.zh_name),
        }
    }
}

/// 索引 0 = 无符号，索引 1 = CNY（人民币）。
pub const CURRENCY_NONE_IDX: usize = 0;
pub const CURRENCY_CNY_IDX: usize = 1;

const fn c(
    code: &'static str,
    symbol: &'static str,
    zh_name: &'static str,
    region_zh: &'static str,
    en_name: &'static str,
    lcid: Option<&'static str>,
    default_decimals: u8,
    space_after_symbol: bool,
    common: bool,
    bare_symbol: bool,
) -> CurrencySpec {
    CurrencySpec {
        code,
        symbol,
        zh_name,
        region_zh,
        en_name,
        lcid,
        default_decimals,
        space_after_symbol,
        common,
        bare_symbol,
    }
}

/// 完整内置币种表：索引 0 为「无」，其后 31 项为置顶常用币种，随后为其余 ISO 4217 全球现行币种（按代码字母序）。
pub const CURRENCIES: &[CurrencySpec] = &[
    // 0: 无货币符号
    c("", "", "无", "不显示符号", "None", None, 2, false, true, false),
    // ── 常用主流币种（置顶）──────────────────────────────────────────────
    c("CNY", "¥", "人民币", "中国", "Chinese Yuan Renminbi RMB", Some("804"), 2, false, true, true),
    c("USD", "$", "美元", "美国", "US Dollar", Some("409"), 2, false, true, true),
    c("EUR", "€", "欧元", "欧元区", "Euro", Some("407"), 2, false, true, true),
    c("GBP", "£", "英镑", "英国", "British Pound Sterling", Some("809"), 2, false, true, false),
    c("JPY", "¥", "日元", "日本", "Japanese Yen", Some("411"), 0, false, true, false),
    c("HKD", "HK$", "港币", "中国香港", "Hong Kong Dollar", Some("C04"), 2, false, true, false),
    c("TWD", "NT$", "新台币", "中国台湾", "New Taiwan Dollar", Some("404"), 2, false, true, false),
    c("MOP", "MOP$", "澳门元", "中国澳门", "Macanese Pataca", Some("1404"), 2, false, true, false),
    c("KRW", "₩", "韩元", "韩国", "South Korean Won", Some("412"), 0, false, true, false),
    c("SGD", "S$", "新加坡元", "新加坡", "Singapore Dollar", Some("4809"), 2, false, true, false),
    c("AUD", "A$", "澳大利亚元", "澳大利亚", "Australian Dollar", Some("C09"), 2, false, true, false),
    c("CAD", "C$", "加拿大元", "加拿大", "Canadian Dollar", Some("1009"), 2, false, true, false),
    c("CHF", "CHF", "瑞士法郎", "瑞士", "Swiss Franc", Some("807"), 2, true, true, false),
    c("NZD", "NZ$", "新西兰元", "新西兰", "New Zealand Dollar", Some("1409"), 2, false, true, false),
    c("THB", "฿", "泰铢", "泰国", "Thai Baht", Some("41E"), 2, false, true, false),
    c("MYR", "RM", "马来西亚林吉特", "马来西亚", "Malaysian Ringgit", Some("43E"), 2, true, true, false),
    c("VND", "₫", "越南盾", "越南", "Vietnamese Dong", Some("42A"), 0, false, true, false),
    c("IDR", "Rp", "印度尼西亚盾", "印度尼西亚", "Indonesian Rupiah", Some("421"), 0, true, true, false),
    c("PHP", "₱", "菲律宾比索", "菲律宾", "Philippine Peso", Some("3409"), 2, false, true, false),
    c("INR", "₹", "印度卢比", "印度", "Indian Rupee", Some("4009"), 2, false, true, false),
    c("RUB", "₽", "俄罗斯卢布", "俄罗斯", "Russian Ruble", Some("419"), 2, false, true, false),
    c("AED", "AED", "阿联酋迪拉姆", "阿联酋", "UAE Dirham", Some("3801"), 2, true, true, false),
    c("SAR", "SAR", "沙特里亚尔", "沙特阿拉伯", "Saudi Riyal", Some("401"), 2, true, true, false),
    c("BRL", "R$", "巴西雷亚尔", "巴西", "Brazilian Real", Some("416"), 2, false, true, false),
    c("MXN", "MX$", "墨西哥比索", "墨西哥", "Mexican Peso", Some("80A"), 2, false, true, false),
    c("TRY", "₺", "土耳其里拉", "土耳其", "Turkish Lira", Some("41F"), 2, false, true, false),
    c("ZAR", "R", "南非兰特", "南非", "South African Rand", Some("1C09"), 2, true, true, false),
    c("SEK", "kr", "瑞典克朗", "瑞典", "Swedish Krona", Some("41D"), 2, true, true, false),
    c("NOK", "kr", "挪威克朗", "挪威", "Norwegian Krone", Some("414"), 2, true, true, false),
    c("DKK", "kr", "丹麦克朗", "丹麦", "Danish Krone", Some("406"), 2, true, true, false),
    c("PLN", "zł", "波兰兹罗提", "波兰", "Polish Zloty", Some("415"), 2, true, true, false),
    // ── 全部其他 ISO 4217 全球现行币种（按三字码升序）────────────────────────
    c("AFN", "AFN", "阿富汗尼", "阿富汗", "Afghan Afghani", Some("48C"), 2, true, false, false),
    c("ALL", "Lek", "阿尔巴尼亚列克", "阿尔巴尼亚", "Albanian Lek", Some("41C"), 2, true, false, false),
    c("AMD", "֏", "亚美尼亚德拉姆", "亚美尼亚", "Armenian Dram", Some("42B"), 2, false, false, false),
    c("ANG", "NAƒ", "荷属安的列斯盾", "库拉索/荷属圣马丁", "Netherlands Antillean Guilder", None, 2, true, false, false),
    c("AOA", "Kz", "安哥拉宽扎", "安哥拉", "Angolan Kwanza", None, 2, true, false, false),
    c("ARS", "AR$", "阿根廷比索", "阿根廷", "Argentine Peso", Some("2C0A"), 2, false, false, false),
    c("AWG", "Afl.", "阿鲁巴弗罗林", "阿鲁巴", "Aruban Florin", None, 2, true, false, false),
    c("AZN", "₼", "阿塞拜疆马纳特", "阿塞拜疆", "Azerbaijani Manat", Some("42C"), 2, false, false, false),
    c("BAM", "KM", "波黑可兑换马克", "波黑", "Bosnia-Herzegovina Convertible Mark", Some("141A"), 2, true, false, false),
    c("BBD", "Bds$", "巴巴多斯元", "巴巴多斯", "Barbadian Dollar", None, 2, false, false, false),
    c("BDT", "৳", "孟加拉塔卡", "孟加拉国", "Bangladeshi Taka", Some("845"), 2, false, false, false),
    c("BGN", "лв", "保加利亚列弗", "保加利亚", "Bulgarian Lev", Some("402"), 2, true, false, false),
    c("BHD", "BHD", "巴林第纳尔", "巴林", "Bahraini Dinar", Some("3C01"), 3, true, false, false),
    c("BIF", "FBu", "布隆迪法郎", "布隆迪", "Burundian Franc", None, 0, true, false, false),
    c("BMD", "BD$", "百慕大元", "百慕大", "Bermudian Dollar", None, 2, false, false, false),
    c("BND", "B$", "文莱元", "文莱", "Brunei Dollar", Some("83E"), 2, false, false, false),
    c("BOB", "Bs.", "玻利维亚诺", "玻利维亚", "Bolivian Boliviano", Some("400A"), 2, true, false, false),
    c("BSD", "BS$", "巴哈马元", "巴哈马", "Bahamian Dollar", None, 2, false, false, false),
    c("BTN", "Nu.", "不丹努尔特鲁姆", "不丹", "Bhutanese Ngultrum", None, 2, true, false, false),
    c("BWP", "P", "博茨瓦纳普拉", "博茨瓦纳", "Botswana Pula", Some("832"), 2, true, false, false),
    c("BYN", "Br", "白俄罗斯卢布", "白俄罗斯", "Belarusian Ruble", Some("423"), 2, true, false, false),
    c("BZD", "BZ$", "伯利兹元", "伯利兹", "Belize Dollar", Some("2809"), 2, false, false, false),
    c("CDF", "FC", "刚果法郎", "刚果（金）", "Congolese Franc", None, 2, true, false, false),
    c("CLP", "CL$", "智利比索", "智利", "Chilean Peso", Some("340A"), 0, false, false, false),
    c("COP", "CO$", "哥伦比亚比索", "哥伦比亚", "Colombian Peso", Some("240A"), 2, false, false, false),
    c("CRC", "₡", "哥斯达黎加科朗", "哥斯达黎加", "Costa Rican Colon", Some("140A"), 2, false, false, false),
    c("CUP", "CUP", "古巴比索", "古巴", "Cuban Peso", None, 2, true, false, false),
    c("CVE", "CVE", "佛得角埃斯库多", "佛得角", "Cape Verdean Escudo", None, 2, true, false, false),
    c("CZK", "Kč", "捷克克朗", "捷克", "Czech Koruna", Some("405"), 2, true, false, false),
    c("DJF", "Fdj", "吉布提法郎", "吉布提", "Djiboutian Franc", None, 0, true, false, false),
    c("DOP", "RD$", "多米尼加比索", "多米尼加", "Dominican Peso", Some("1C0A"), 2, false, false, false),
    c("DZD", "DZD", "阿尔及利亚第纳尔", "阿尔及利亚", "Algerian Dinar", Some("1401"), 2, true, false, false),
    c("EGP", "EGP", "埃及镑", "埃及", "Egyptian Pound", Some("C01"), 2, true, false, false),
    c("ERN", "Nfk", "厄立特里亚纳克法", "厄立特里亚", "Eritrean Nakfa", None, 2, true, false, false),
    c("ETB", "ETB", "埃塞俄比亚比尔", "埃塞俄比亚", "Ethiopian Birr", Some("45E"), 2, true, false, false),
    c("FJD", "FJ$", "斐济元", "斐济", "Fijian Dollar", None, 2, false, false, false),
    c("FKP", "FK£", "福克兰群岛镑", "福克兰群岛", "Falkland Islands Pound", None, 2, false, false, false),
    c("GEL", "₾", "格鲁吉亚拉里", "格鲁吉亚", "Georgian Lari", Some("437"), 2, false, false, false),
    c("GHS", "₵", "加纳塞地", "加纳", "Ghanaian Cedi", None, 2, false, false, false),
    c("GIP", "GI£", "直布罗陀镑", "直布罗陀", "Gibraltar Pound", None, 2, false, false, false),
    c("GMD", "GMD", "冈比亚达拉西", "冈比亚", "Gambian Dalasi", None, 2, true, false, false),
    c("GNF", "FG", "几内亚法郎", "几内亚", "Guinean Franc", None, 0, true, false, false),
    c("GTQ", "Q", "危地马拉格查尔", "危地马拉", "Guatemalan Quetzal", Some("100A"), 2, true, false, false),
    c("GYD", "GY$", "圭亚那元", "圭亚那", "Guyanese Dollar", None, 2, false, false, false),
    c("HNL", "L", "洪都拉斯伦皮拉", "洪都拉斯", "Honduran Lempira", Some("480A"), 2, true, false, false),
    c("HTG", "G", "海地古德", "海地", "Haitian Gourde", None, 2, true, false, false),
    c("HUF", "Ft", "匈牙利福林", "匈牙利", "Hungarian Forint", Some("40E"), 2, true, false, false),
    c("ILS", "₪", "以色列新谢克尔", "以色列", "Israeli New Shekel", Some("40D"), 2, false, false, false),
    c("IQD", "IQD", "伊拉克第纳尔", "伊拉克", "Iraqi Dinar", Some("801"), 3, true, false, false),
    c("IRR", "IRR", "伊朗里亚尔", "伊朗", "Iranian Rial", Some("429"), 2, true, false, false),
    c("ISK", "kr", "冰岛克朗", "冰岛", "Icelandic Krona", Some("40F"), 0, true, false, false),
    c("JMD", "J$", "牙买加元", "牙买加", "Jamaican Dollar", Some("2009"), 2, false, false, false),
    c("JOD", "JOD", "约旦第纳尔", "约旦", "Jordanian Dinar", Some("2C01"), 3, true, false, false),
    c("KES", "KSh", "肯尼亚先令", "肯尼亚", "Kenyan Shilling", Some("441"), 2, true, false, false),
    c("KGS", "KGS", "吉尔吉斯斯坦索姆", "吉尔吉斯斯坦", "Kyrgyzstani Som", Some("440"), 2, true, false, false),
    c("KHR", "៛", "柬埔寨瑞尔", "柬埔寨", "Cambodian Riel", Some("453"), 2, false, false, false),
    c("KMF", "CF", "科摩罗法郎", "科摩罗", "Comorian Franc", None, 0, true, false, false),
    c("KPW", "KPW", "朝鲜圆", "朝鲜", "North Korean Won", None, 2, true, false, false),
    c("KWD", "KWD", "科威特第纳尔", "科威特", "Kuwaiti Dinar", Some("3401"), 3, true, false, false),
    c("KYD", "CI$", "开曼群岛元", "开曼群岛", "Cayman Islands Dollar", None, 2, false, false, false),
    c("KZT", "₸", "哈萨克斯坦坚戈", "哈萨克斯坦", "Kazakhstani Tenge", Some("43F"), 2, false, false, false),
    c("LAK", "₭", "老挝基普", "老挝", "Lao Kip", Some("454"), 2, false, false, false),
    c("LBP", "LBP", "黎巴嫩镑", "黎巴嫩", "Lebanese Pound", Some("3001"), 2, true, false, false),
    c("LKR", "Rs", "斯里兰卡卢比", "斯里兰卡", "Sri Lankan Rupee", Some("45B"), 2, true, false, false),
    c("LRD", "L$", "利比里亚元", "利比里亚", "Liberian Dollar", None, 2, false, false, false),
    c("LSL", "LSL", "莱索托洛蒂", "莱索托", "Lesotho Loti", None, 2, true, false, false),
    c("LYD", "LYD", "利比亚第纳尔", "利比亚", "Libyan Dinar", Some("1001"), 3, true, false, false),
    c("MAD", "MAD", "摩洛哥迪拉姆", "摩洛哥", "Moroccan Dirham", Some("1801"), 2, true, false, false),
    c("MDL", "MDL", "摩尔多瓦列伊", "摩尔多瓦", "Moldovan Leu", None, 2, true, false, false),
    c("MGA", "Ar", "马达加斯加阿里亚里", "马达加斯加", "Malagasy Ariary", None, 2, true, false, false),
    c("MKD", "ден", "北马其顿第纳尔", "北马其顿", "Macedonian Denar", Some("42F"), 2, true, false, false),
    c("MMK", "MMK", "缅甸元", "缅甸", "Myanmar Kyat", Some("455"), 2, true, false, false),
    c("MNT", "₮", "蒙古图格里克", "蒙古", "Mongolian Tugrik", Some("450"), 2, false, false, false),
    c("MRU", "MRU", "毛里塔尼亚乌吉亚", "毛里塔尼亚", "Mauritanian Ouguiya", None, 2, true, false, false),
    c("MUR", "MUR", "毛里求斯卢比", "毛里求斯", "Mauritian Rupee", None, 2, true, false, false),
    c("MVR", "MVR", "马尔代夫拉菲亚", "马尔代夫", "Maldivian Rufiyaa", Some("465"), 2, true, false, false),
    c("MWK", "MK", "马拉维克瓦查", "马拉维", "Malawian Kwacha", None, 2, true, false, false),
    c("MZN", "MT", "莫桑比克梅蒂卡尔", "莫桑比克", "Mozambican Metical", None, 2, true, false, false),
    c("NAD", "N$", "纳米比亚元", "纳米比亚", "Namibian Dollar", None, 2, false, false, false),
    c("NGN", "₦", "尼日利亚奈拉", "尼日利亚", "Nigerian Naira", Some("468"), 2, false, false, false),
    c("NIO", "C$N", "尼加拉瓜科多巴", "尼加拉瓜", "Nicaraguan Cordoba", Some("4C0A"), 2, true, false, false),
    c("NPR", "Rs", "尼泊尔卢比", "尼泊尔", "Nepalese Rupee", Some("461"), 2, true, false, false),
    c("OMR", "OMR", "阿曼里亚尔", "阿曼", "Omani Rial", Some("2001"), 3, true, false, false),
    c("PAB", "B/.", "巴拿马巴波亚", "巴拿马", "Panamanian Balboa", Some("180A"), 2, true, false, false),
    c("PEN", "S/", "秘鲁索尔", "秘鲁", "Peruvian Sol", Some("280A"), 2, true, false, false),
    c("PGK", "PGK", "巴布亚新几内亚基那", "巴布亚新几内亚", "Papua New Guinean Kina", None, 2, true, false, false),
    c("PKR", "Rs", "巴基斯坦卢比", "巴基斯坦", "Pakistani Rupee", Some("420"), 2, true, false, false),
    c("PYG", "₲", "巴拉圭瓜拉尼", "巴拉圭", "Paraguayan Guarani", Some("3C0A"), 0, false, false, false),
    c("QAR", "QAR", "卡塔尔里亚尔", "卡塔尔", "Qatari Riyal", Some("4001"), 2, true, false, false),
    c("RON", "lei", "罗马尼亚列伊", "罗马尼亚", "Romanian Leu", Some("418"), 2, true, false, false),
    c("RSD", "RSD", "塞尔维亚第纳尔", "塞尔维亚", "Serbian Dinar", Some("241A"), 2, true, false, false),
    c("RWF", "RF", "卢旺达法郎", "卢旺达", "Rwandan Franc", Some("487"), 0, true, false, false),
    c("SBD", "SI$", "所罗门群岛元", "所罗门群岛", "Solomon Islands Dollar", None, 2, false, false, false),
    c("SCR", "SCR", "塞舌尔卢比", "塞舌尔", "Seychellois Rupee", None, 2, true, false, false),
    c("SDG", "SDG", "苏丹镑", "苏丹", "Sudanese Pound", None, 2, true, false, false),
    c("SHP", "SH£", "圣赫勒拿镑", "圣赫勒拿", "Saint Helena Pound", None, 2, false, false, false),
    c("SLE", "Le", "塞拉利昂利昂", "塞拉利昂", "Sierra Leonean Leone", None, 2, true, false, false),
    c("SOS", "SOS", "索马里先令", "索马里", "Somali Shilling", None, 2, true, false, false),
    c("SRD", "SR$", "苏里南元", "苏里南", "Surinamese Dollar", None, 2, false, false, false),
    c("SSP", "SSP", "南苏丹镑", "南苏丹", "South Sudanese Pound", None, 2, true, false, false),
    c("STN", "Db", "圣多美和普林西比多布拉", "圣多美和普林西比", "Sao Tome and Principe Dobra", None, 2, true, false, false),
    c("SVC", "SVC", "萨尔瓦多科朗", "萨尔瓦多", "Salvadoran Colon", Some("440A"), 2, true, false, false),
    c("SYP", "SYP", "叙利亚镑", "叙利亚", "Syrian Pound", Some("2801"), 2, true, false, false),
    c("SZL", "SZL", "斯威士兰里兰吉尼", "斯威士兰", "Swazi Lilangeni", None, 2, true, false, false),
    c("TJS", "TJS", "塔吉克斯坦索莫尼", "塔吉克斯坦", "Tajikistani Somoni", Some("428"), 2, true, false, false),
    c("TMT", "TMT", "土库曼斯坦马纳特", "土库曼斯坦", "Turkmenistani Manat", Some("442"), 2, true, false, false),
    c("TND", "TND", "突尼斯第纳尔", "突尼斯", "Tunisian Dinar", Some("1C01"), 3, true, false, false),
    c("TOP", "T$", "汤加潘加", "汤加", "Tongan Pa'anga", None, 2, false, false, false),
    c("TTD", "TT$", "特立尼达和多巴哥元", "特立尼达和多巴哥", "Trinidad and Tobago Dollar", Some("2C09"), 2, false, false, false),
    c("TZS", "TSh", "坦桑尼亚先令", "坦桑尼亚", "Tanzanian Shilling", None, 2, true, false, false),
    c("UAH", "₴", "乌克兰格里夫纳", "乌克兰", "Ukrainian Hryvnia", Some("422"), 2, false, false, false),
    c("UGX", "USh", "乌干达先令", "乌干达", "Ugandan Shilling", None, 0, true, false, false),
    c("UYU", "UY$", "乌拉圭比索", "乌拉圭", "Uruguayan Peso", Some("380A"), 2, false, false, false),
    c("UZS", "UZS", "乌兹别克斯坦苏姆", "乌兹别克斯坦", "Uzbekistani Som", Some("443"), 2, true, false, false),
    c("VES", "Bs.S", "委内瑞拉主权玻利瓦尔", "委内瑞拉", "Venezuelan Bolivar Soberano", Some("200A"), 2, true, false, false),
    c("VUV", "VT", "瓦努阿图瓦图", "瓦努阿图", "Vanuatu Vatu", None, 0, true, false, false),
    c("WST", "WS$", "萨摩亚塔拉", "萨摩亚", "Samoan Tala", None, 2, false, false, false),
    c("XAF", "FCFA", "中非法郎", "中部非洲", "Central African CFA Franc", None, 0, true, false, false),
    c("XAG", "XAG", "白银（盎司）", "贵金属", "Silver Ounce", None, 2, true, false, false),
    c("XAU", "XAU", "黄金（盎司）", "贵金属", "Gold Ounce", None, 2, true, false, false),
    c("XCD", "EC$", "东加勒比元", "东加勒比", "East Caribbean Dollar", None, 2, false, false, false),
    c("XCG", "Cg", "加勒比盾", "库拉索/荷属圣马丁", "Caribbean Guilder", None, 2, true, false, false),
    c("XDR", "SDR", "特别提款权", "国际货币基金组织", "Special Drawing Rights IMF", None, 2, true, false, false),
    c("XOF", "CFA", "西非法郎", "西部非洲", "West African CFA Franc", Some("80C"), 0, true, false, false),
    c("XPF", "CFPF", "太平洋法郎", "法属太平洋领地", "CFP Franc", None, 0, true, false, false),
    c("YER", "YER", "也门里亚尔", "也门", "Yemeni Rial", Some("2401"), 2, true, false, false),
    c("ZMW", "ZK", "赞比亚克瓦查", "赞比亚", "Zambian Kwacha", None, 2, true, false, false),
    c("ZWG", "ZiG", "津巴布韦金", "津巴布韦", "Zimbabwe Gold", None, 2, true, false, false),
];

/// 按索引安全获取币种，越界时回退到人民币（索引 1）。
#[inline]
pub fn get(idx: usize) -> &'static CurrencySpec {
    CURRENCIES.get(idx).unwrap_or(&CURRENCIES[CURRENCY_CNY_IDX])
}

/// 按 ISO 4217 代码（不区分大小写，`"NONE"` / `""` 对应索引 0）查找币种索引。
pub fn find_by_code(code: &str) -> Option<usize> {
    let t = code.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("NONE") {
        return Some(CURRENCY_NONE_IDX);
    }
    if t.eq_ignore_ascii_case("RMB") {
        return Some(CURRENCY_CNY_IDX);
    }
    CURRENCIES
        .iter()
        .position(|c| c.code.eq_ignore_ascii_case(t))
}

/// 按关键字过滤币种索引（支持符号、ISO 代码、中文名、地区名、英文名模糊匹配，精确代码/符号命中排在最前）。
pub fn search_indices(query: &str) -> Vec<usize> {
    let q = query.trim();
    if q.is_empty() {
        return (0..CURRENCIES.len()).collect();
    }
    let ql = q.to_lowercase();
    let mut exact = Vec::new();
    let mut common_hits = Vec::new();
    let mut other_hits = Vec::new();

    for (idx, spec) in CURRENCIES.iter().enumerate() {
        let code_l = spec.code.to_lowercase();
        let sym_l = spec.symbol.to_lowercase();
        let exact_match = (!code_l.is_empty() && code_l == ql)
            || (!sym_l.is_empty() && sym_l == ql)
            || (ql == "rmb" && spec.code == "CNY")
            || (ql == "￥" && spec.symbol == "¥")
            || (spec.is_none() && (ql == "无" || ql == "none"));
        if exact_match {
            exact.push(idx);
            continue;
        }
        let matched = code_l.contains(&ql)
            || sym_l.contains(&ql)
            || spec.zh_name.to_lowercase().contains(&ql)
            || spec.region_zh.to_lowercase().contains(&ql)
            || spec.en_name.to_lowercase().contains(&ql);
        if matched {
            if spec.common {
                common_hits.push(idx);
            } else {
                other_hits.push(idx);
            }
        }
    }
    exact.extend(common_hits);
    exact.extend(other_hits);
    exact
}

/// 构造标准「货币」数字格式串。
/// - `neg`: `0` = `-¥1,234.10`，`1` = `[Red]-¥1,234.10`，`2` = `(¥1,234.10)`，`3` = `[Red](¥1,234.10)`，`4` = `[Red]¥1,234.10`
pub fn build_currency_format(
    idx: usize,
    mode: CurrencyDisplayMode,
    decimals: u8,
    neg: u8,
) -> String {
    let spec = get(idx);
    let base = decimal_base(decimals, true);
    let tok = spec.format_token(mode);
    let sp = if !tok.is_empty()
        && (mode == CurrencyDisplayMode::IsoCode || spec.space_after_symbol)
    {
        " "
    } else {
        ""
    };
    let pfx = format!("{tok}{sp}");
    match neg {
        1 => format!("{pfx}{base};[Red]-{pfx}{base}"),
        2 => format!("{pfx}{base};({pfx}{base})"),
        3 => format!("{pfx}{base};[Red]({pfx}{base})"),
        4 => format!("{pfx}{base};[Red]{pfx}{base}"),
        _ => format!("{pfx}{base}"),
    }
}

/// 构造标准 Excel「会计专用」数字格式串（符号左贴边、数值右对齐，中间 `* ` 平铺填充）。
pub fn build_accounting_format(idx: usize, mode: CurrencyDisplayMode, decimals: u8) -> String {
    let spec = get(idx);
    let base = decimal_base(decimals, true);
    let tok = spec.format_token(mode);
    let zero_q = "?".repeat((decimals as usize).min(15));
    if tok.is_empty() {
        format!("_-* {base}_-;-* {base}_-;_-* \"-\"{zero_q}_-;_-@_-")
    } else {
        format!("_ {tok}* {base}_ ;_ {tok}* -{base}_ ;_ {tok}* \"-\"{zero_q}_ ;_ @_ ")
    }
}

/// 按 ISO 代码快速构造「会计专用」格式串（用于 Ribbon 快捷币种下拉）。
pub fn quick_accounting_format_by_code(code: &str) -> String {
    let idx = find_by_code(code).unwrap_or(CURRENCY_CNY_IDX);
    let spec = get(idx);
    build_accounting_format(idx, CurrencyDisplayMode::Symbol, spec.default_decimals)
}

/// 按 ISO 代码快速构造「货币」格式串（用于 Ribbon / 透视表快捷币种菜单）。
pub fn quick_currency_format_by_code(code: &str) -> String {
    let idx = find_by_code(code).unwrap_or(CURRENCY_CNY_IDX);
    let spec = get(idx);
    build_currency_format(idx, CurrencyDisplayMode::Symbol, spec.default_decimals, 0)
}

fn decimal_base(decimals: u8, thousands: bool) -> String {
    let int_part = if thousands { "#,##0" } else { "0" };
    if decimals == 0 {
        int_part.to_string()
    } else {
        format!("{int_part}.{}", "0".repeat((decimals as usize).min(15)))
    }
}

/// 格式对话框回显解析结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatInspection {
    /// 分类下标：0常规 1数值 2货币 3会计专用 4日期 5时间 6百分比 7分数 8科学记数 9文本 10特殊 11自定义
    pub category: u8,
    /// 小数位数（默认 2）
    pub decimals: u8,
    /// 是否含千分位分隔符
    pub thousands_sep: bool,
    /// 负数风格（0: `-x`, 1: `[Red]-x`, 2: `(x)`, 3: `[Red](x)`, 4: `[Red]x`）
    pub neg_style: u8,
    /// 零值显示模式（0: 默认 0, 1: 横线 "-", 2: 隐藏 ""）
    pub zero_mode: u8,
    /// 百分比风格（0: 常规, 1: 正负号, 2: 红涨绿跌, 3: 绿涨红跌）
    pub pct_style: u8,
    /// 科学记数是否为工程计数法（`##0` 开头）
    pub engineering: bool,
    /// 匹配到的币种索引（货币/会计模式下有效；其他模式下默认 `CURRENCY_CNY_IDX`）
    pub currency_idx: usize,
    /// 匹配到的币种显示模式（符号 / ISO 代码）
    pub currency_mode: CurrencyDisplayMode,
}

impl Default for FormatInspection {
    fn default() -> Self {
        Self {
            category: 0,
            decimals: 2,
            thousands_sep: true,
            neg_style: 0,
            zero_mode: 0,
            pct_style: 0,
            engineering: false,
            currency_idx: CURRENCY_CNY_IDX,
            currency_mode: CurrencyDisplayMode::Symbol,
        }
    }
}

/// 从任意 Excel / CELLAN 数字格式串解析出分类、币种、小数位、千分位和负数风格，
/// 用于 `Ctrl+1` 设置单元格格式对话框回显与 Ribbon 数字格式显示标签。
pub fn inspect_number_format(fmt: &str) -> FormatInspection {
    let trimmed = fmt.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("general")
        || trimmed.eq_ignore_ascii_case("g/通用格式")
    {
        return FormatInspection::default();
    }
    if trimmed == "@" {
        return FormatInspection {
            category: 9,
            ..Default::default()
        };
    }

    let first_sec = first_section(trimmed);
    let lower_first = first_sec.to_ascii_lowercase();
    if is_date_format(first_sec) {
        let unquoted = strip_quotes_and_brackets(first_sec);
        let unquoted_lower = unquoted.to_ascii_lowercase();
        let has_date_tok = unquoted_lower.contains('y')
            || unquoted_lower.contains('d')
            || unquoted_lower.contains("aaa")
            || (unquoted_lower.contains('m')
                && !unquoted_lower.contains('h')
                && !unquoted_lower.contains('s')
                && !unquoted_lower.contains(':'));
        let has_time_tok = unquoted_lower.contains('h')
            || unquoted_lower.contains(':')
            || crate::style::is_elapsed_time_format(first_sec);
        let cat = if has_time_tok && !has_date_tok { 5 } else { 4 };
        return FormatInspection {
            category: cat,
            ..Default::default()
        };
    }

    if lower_first.contains("[dbnum") || crate::number_format_catalog::is_primary_special_format(trimmed) {
        return FormatInspection {
            category: 10,
            ..Default::default()
        };
    }

    let unquoted = strip_quotes_and_brackets(first_sec);

    // 百分比（排除带千倍缩放逗号或换行的自定义万元技巧，如 `0.00,,"万元"\n%`）
    if unquoted.contains('%') {
        if has_scaling_comma(&unquoted) || first_sec.contains('\n') {
            return FormatInspection {
                category: 11,
                ..Default::default()
            };
        }
        let pct_style = detect_pct_style(trimmed);
        return FormatInspection {
            category: 6,
            decimals: parse_decimals(first_sec).unwrap_or(0),
            thousands_sep: unquoted.contains(','),
            pct_style,
            ..Default::default()
        };
    }
    // 科学记数
    if has_scientific_exp(&unquoted) {
        let engineering = unquoted.trim_start().starts_with("##0");
        return FormatInspection {
            category: 8,
            decimals: parse_decimals(first_sec).unwrap_or(0),
            engineering,
            ..Default::default()
        };
    }

    let has_accounting_star = has_unquoted_char(first_sec, '*');
    let detected_currency = detect_currency_in_format_tagged(first_sec);
    let decimals = parse_decimals(first_sec).unwrap_or(0);
    let thousands_sep = unquoted.contains(',');
    let neg_style = detect_neg_style(trimmed);
    let zero_mode = detect_zero_mode(trimmed);
    let scaled = has_scaling_comma(&unquoted);
    let extra_lit_with_bracket = detected_currency.is_some_and(|(_, _, from_bracket)| from_bracket)
        && extract_literal_prefix_and_suffix(first_sec)
            .chars()
            .any(|c| !matches!(c, ' ' | '-' | '+' | '(' | ')'));

    // 带千/百万缩放逗号或币种外附加自定义单位（如 `$#,##0.00,,"M"`、`¥#,##0.00,"千"`、`[$¥-804]#,##0.00"万元"`）
    // 归入「自定义」(11)，避免经 `Ctrl+1` 确认后丢失缩放造成千倍至百万倍显示错误。
    if scaled || extra_lit_with_bracket {
        return FormatInspection {
            category: 11,
            ..Default::default()
        };
    }

    // 会计专用（含未加引号的 `*<ch>` 重复填充，如 `_ ¥* #,##0.00_ ` 或 `_-* #,##0.00_-`）
    // 必须在分数判断之前，因为会计零值段通常含 `"-"??`
    if has_accounting_star {
        let (currency_idx, currency_mode) = detected_currency
            .map(|(i, m, _)| (i, m))
            .unwrap_or((CURRENCY_NONE_IDX, CurrencyDisplayMode::Symbol));
        return FormatInspection {
            category: 3,
            decimals,
            thousands_sep: true,
            neg_style: 0,
            currency_idx,
            currency_mode,
            ..Default::default()
        };
    }

    // 分数（必须同时包含未加引号的 `/` 与 `?`）
    if unquoted.contains('/') && unquoted.contains('?') {
        return FormatInspection {
            category: 7,
            ..Default::default()
        };
    }

    // 货币
    if let Some((currency_idx, currency_mode, _)) = detected_currency {
        return FormatInspection {
            category: 2,
            decimals,
            thousands_sep,
            neg_style,
            zero_mode,
            currency_idx,
            currency_mode,
            ..Default::default()
        };
    }

    // 数值（若带自定义单位字面量、转义小数点掩码或末尾缩放逗号且未命中内置「特殊」预设，归入「自定义」避免误覆盖）
    if unquoted.contains('0') || unquoted.contains('#') {
        let lit = extract_literal_prefix_and_suffix(first_sec);
        let has_custom_lit = lit
            .chars()
            .any(|c| !matches!(c, ' ' | '-' | '+' | '(' | ')'));
        if has_custom_lit || has_scaling_comma(&unquoted) {
            return FormatInspection {
                category: 11,
                ..Default::default()
            };
        }
        return FormatInspection {
            category: 1,
            decimals,
            thousands_sep,
            neg_style,
            zero_mode,
            ..Default::default()
        };
    }

    FormatInspection {
        category: 11,
        ..Default::default()
    }
}

/// 从数字格式串中检测币种及其显示模式（符号 / ISO 代码）。
pub fn detect_currency_in_format(fmt: &str) -> Option<(usize, CurrencyDisplayMode)> {
    detect_currency_in_format_tagged(fmt).map(|(idx, mode, _)| (idx, mode))
}

fn detect_currency_in_format_tagged(fmt: &str) -> Option<(usize, CurrencyDisplayMode, bool)> {
    let sec = first_section(fmt);

    // 1) 优先解析标准 Excel `[$sym-LCID]` / `[$sym]` 方括号标记
    let mut chars = sec.chars().peekable();
    let mut in_quote = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => in_quote = !in_quote,
            '\\' | '!' | '_' | '*' if !in_quote => {
                let _ = chars.next();
            }
            '[' if !in_quote => {
                let mut buf = String::new();
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                    buf.push(c2);
                }
                if let Some(rest) = buf.strip_prefix('$') {
                    let (raw_sym, raw_lcid) = match rest.split_once('-') {
                        Some((s, l)) => (s.trim(), Some(l.trim())),
                        None => (rest.trim(), None),
                    };
                    if raw_sym.is_empty() {
                        continue; // `[$-804]` 仅表示区域设置，不含货币符号
                    }
                    if let Some((idx, mode)) = match_bracket_currency(raw_sym, raw_lcid) {
                        return Some((idx, mode, true));
                    }
                }
            }
            _ => {}
        }
    }

    // 2) 检查引号外或引号内的显式货币符号（如 `¥#,##0.00`、`HK$#,##0.00`、`"$ "#,##0.00`）
    let lit = extract_literal_prefix_and_suffix(sec);
    let lit_t = lit.trim();
    if !lit_t.is_empty() {
        if let Some((idx, mode)) = match_literal_currency(lit_t) {
            return Some((idx, mode, false));
        }
    }
    None
}

fn match_bracket_currency(
    raw_sym: &str,
    raw_lcid: Option<&str>,
) -> Option<(usize, CurrencyDisplayMode)> {
    let norm_sym = if raw_sym == "￥" { "¥" } else { raw_sym };
    let norm_lcid = raw_lcid
        .map(|l| l.trim_start_matches('0'))
        .filter(|l| !l.is_empty());

    // 1) (符号 + LCID) 精确匹配，完美区分 CNY(¥-804)/JPY(¥-411) 与 SEK/NOK/DKK/ISK(kr)
    if let Some(lcid) = norm_lcid {
        if let Some(idx) = CURRENCIES.iter().enumerate().skip(1).find_map(|(i, spec)| {
            let spec_lcid = spec.lcid.map(|l| l.trim_start_matches('0'));
            (spec.symbol == norm_sym && spec_lcid.is_some_and(|sl| sl.eq_ignore_ascii_case(lcid)))
                .then_some(i)
        }) {
            return Some((idx, CurrencyDisplayMode::Symbol));
        }
        // 2) (代码 + LCID) 精确匹配（如 [$AED-3801]、[$SAR-401]、[$USD-409]）
        if let Some(idx) = CURRENCIES.iter().enumerate().skip(1).find_map(|(i, spec)| {
            let spec_lcid = spec.lcid.map(|l| l.trim_start_matches('0'));
            (spec.code.eq_ignore_ascii_case(norm_sym)
                && spec_lcid.is_some_and(|sl| sl.eq_ignore_ascii_case(lcid)))
            .then_some(i)
        }) {
            let mode = if CURRENCIES[idx].symbol.eq_ignore_ascii_case(CURRENCIES[idx].code) {
                CurrencyDisplayMode::Symbol
            } else {
                CurrencyDisplayMode::IsoCode
            };
            return Some((idx, mode));
        }
    }

    // 3) 精确 ISO 4217 三字码匹配（优先于 LCID-only 回退，避免 `[$USD-804]` 误判为 CNY）
    if norm_sym.len() == 3 && norm_sym.bytes().all(|b| b.is_ascii_alphabetic()) {
        if let Some(idx) = find_by_code(norm_sym) {
            if idx != CURRENCY_NONE_IDX {
                let mode = if CURRENCIES[idx].symbol.eq_ignore_ascii_case(CURRENCIES[idx].code)
                    && (CURRENCIES[idx].lcid.is_none() || raw_lcid.is_some())
                {
                    CurrencyDisplayMode::Symbol
                } else {
                    CurrencyDisplayMode::IsoCode
                };
                return Some((idx, mode));
            }
        }
    }

    // 裸 `$` 等符号由 LCID 指明国家：`[$$-C09]` 是澳元，不是美元。
    if let Some(lcid) = norm_lcid
        && let Some(idx) = CURRENCIES.iter().enumerate().skip(1).find_map(|(i, spec)| {
            (!norm_sym.is_empty()
                && spec.symbol.ends_with(norm_sym)
                && spec.lcid.is_some_and(|l| l.trim_start_matches('0').eq_ignore_ascii_case(lcid)))
            .then_some(i)
        })
    {
        return Some((idx, CurrencyDisplayMode::Symbol));
    }

    // 4) 精确符号匹配（优先于 LCID-only 回退，避免 `[$£-409]`->USD、`[$$-804]`->CNY、`[$HK$-804]`->CNY）
    if let Some(idx) = CURRENCIES
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(i, spec)| (spec.symbol == norm_sym).then_some(i))
    {
        return Some((idx, CurrencyDisplayMode::Symbol));
    }

    // 5) 常见别名（优先于 LCID-only 回退）
    if let Some(hit) = match norm_sym {
        "US$" => find_by_code("USD").map(|i| (i, CurrencyDisplayMode::Symbol)),
        "CN¥" | "RMB" => Some((CURRENCY_CNY_IDX, CurrencyDisplayMode::Symbol)),
        "JP¥" => find_by_code("JPY").map(|i| (i, CurrencyDisplayMode::Symbol)),
        "AU$" => find_by_code("AUD").map(|i| (i, CurrencyDisplayMode::Symbol)),
        "CA$" => find_by_code("CAD").map(|i| (i, CurrencyDisplayMode::Symbol)),
        "SG$" => find_by_code("SGD").map(|i| (i, CurrencyDisplayMode::Symbol)),
        _ => None,
    } {
        return Some(hit);
    }

    // 6) 仅凭 LCID 回退（用于未入表的本地化字形，如旧文件里的 `[$د.إ.-3801]`）
    if let Some(lcid) = norm_lcid {
        if let Some(idx) = CURRENCIES.iter().enumerate().skip(1).find_map(|(i, spec)| {
            spec.lcid
                .map(|l| l.trim_start_matches('0'))
                .is_some_and(|sl| sl.eq_ignore_ascii_case(lcid))
                .then_some(i)
        }) {
            return Some((idx, CurrencyDisplayMode::Symbol));
        }
    }

    None
}

fn match_literal_currency(lit: &str) -> Option<(usize, CurrencyDisplayMode)> {
    // 清理占位符号（-、+、括号、空白）
    let cleaned = lit
        .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '-' | '+' | '(' | ')' | '_'))
        .trim();
    if cleaned.is_empty() {
        return None;
    }
    let norm = if cleaned == "￥" { "¥" } else { cleaned };

    // 仅匹配含真实非纯 ASCII 字母货币符号的字面量（如 `¥`、`$`、`€`、`£`、`HK$`、`Kč`、`zł`），
    // 防止普通单位字面量（`"KM"`、`"L"`、`"G"`、`"MT"`、`"P"`、`"Q"`、`"R"`、`"Ft"`、`"Db"`）误判为冷门币种。
    let pure_ascii_word = norm
        .bytes()
        .all(|b| b.is_ascii_alphabetic() || b == b'.');
    if !pure_ascii_word {
        if let Some(idx) = CURRENCIES
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, spec)| (spec.symbol == norm).then_some(i))
        {
            return Some((idx, CurrencyDisplayMode::Symbol));
        }
        return match norm {
            "US$" => find_by_code("USD").map(|i| (i, CurrencyDisplayMode::Symbol)),
            "CN¥" => Some((CURRENCY_CNY_IDX, CurrencyDisplayMode::Symbol)),
            "JP¥" => find_by_code("JPY").map(|i| (i, CurrencyDisplayMode::Symbol)),
            "AU$" => find_by_code("AUD").map(|i| (i, CurrencyDisplayMode::Symbol)),
            "CA$" => find_by_code("CAD").map(|i| (i, CurrencyDisplayMode::Symbol)),
            "SG$" => find_by_code("SGD").map(|i| (i, CurrencyDisplayMode::Symbol)),
            _ => None,
        };
    }

    // 纯 ASCII 字母字面量仅认无歧义的安全 ISO 4217 三字码（排除 `"TOP"`/`"ALL"`/`"CUP"` 等普通词）
    if norm.len() == 3
        && norm.bytes().all(|b| b.is_ascii_uppercase())
        && is_safe_auto_parse_iso_code(norm)
    {
        if let Some(idx) = find_by_code(norm) {
            if idx != CURRENCY_NONE_IDX {
                return Some((idx, CurrencyDisplayMode::IsoCode));
            }
        }
    }

    None
}

/// 供 Ribbon「数字格式」下拉框显示的简明中文标签。
pub fn friendly_format_label(code: &str) -> String {
    match code {
        "" | "General" | "G/通用格式" => "常规".to_string(),
        "#,##0.00" => "数值".to_string(),
        "¥#,##0.00" => "货币".to_string(),
        "0%" => "百分比".to_string(),
        "0.0%" => "百分比 (0.0%)".to_string(),
        "[DBNum2][$¥-804]#,##0.00" => "人民币大写".to_string(),
        "[DBNum2]G/通用格式" => "中文大写数字".to_string(),
        "[DBNum1]G/通用格式" => "中文小写数字".to_string(),
        "yyyy-mm-dd" => "日期".to_string(),
        "yyyy-mm-dd hh:mm" => "日期时间".to_string(),
        "_-* ¥#,##0.00_-;-* ¥#,##0.00_-;_-* \"-\"??_-;_-@_-"
        | "_ ¥* #,##0.00_ ;_ ¥* -#,##0.00_ ;_ ¥* \"-\"??_ ;_ @_ " => "会计".to_string(),
        "_-* #,##0.00_-;-* #,##0.00_-;_-* \"-\"??_-;_-@_-" => "会计（无符号）".to_string(),
        "0.00E+00" => "科学计数".to_string(),
        "# ?/?" => "分数".to_string(),
        "@" => "文本".to_string(),
        other => {
            if let Some(lbl) = crate::number_format_catalog::special_ribbon_label(other) {
                return lbl.to_string();
            }
            let info = inspect_number_format(other);
            match info.category {
                2 => {
                    let spec = get(info.currency_idx);
                    if spec.is_none() {
                        "货币".to_string()
                    } else {
                        format!("货币 ({})", spec.code)
                    }
                }
                3 => {
                    let spec = get(info.currency_idx);
                    if spec.is_none() {
                        "会计（无符号）".to_string()
                    } else {
                        format!("会计 ({})", spec.code)
                    }
                }
                _ => other.to_string(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 单元格输入自动币种识别（供 input_parse.rs 与 errors.rs 复用）
// ---------------------------------------------------------------------------

/// 唯一单字符 Unicode 货币符号 -> ISO 4217 代码（不会与任何普通单词/数字冲突）。
pub fn unique_unicode_currency_char(ch: char) -> Option<&'static str> {
    match ch {
        '¥' | '￥' => Some("CNY"),
        '$' => Some("USD"),
        '€' => Some("EUR"),
        '£' => Some("GBP"),
        '₩' => Some("KRW"),
        '₹' => Some("INR"),
        '₽' => Some("RUB"),
        '฿' => Some("THB"),
        '₫' => Some("VND"),
        '₱' => Some("PHP"),
        '₺' => Some("TRY"),
        '₪' => Some("ILS"),
        '₴' => Some("UAH"),
        '₦' => Some("NGN"),
        '৳' => Some("BDT"),
        '₵' => Some("GHS"),
        '₡' => Some("CRC"),
        '₲' => Some("PYG"),
        '₸' => Some("KZT"),
        '₼' => Some("AZN"),
        '₾' => Some("GEL"),
        '₮' => Some("MNT"),
        '₭' => Some("LAK"),
        '៛' => Some("KHR"),
        '֏' => Some("AMD"),
        _ => None,
    }
}

/// 解析输入字符串开头的货币符号或安全 ISO 币种代码前缀。
///
/// 返回 `(用于自动数字格式的货币前缀, 去除货币前缀后的剩余串)`：
/// - 符号前缀（`¥`/`￥`/`$`/`€`/`£`/`₩`/`₹`/`₽`/`฿`/`₫`/`₱`/`₺`/`₪`/`₴`/`₦`/`৳`/`₵`/`₡`/`₲`/`₸`/`₼`/`₾`/`₮`/`₭`/`៛`/`֏`
///   以及多字符 `HK$`/`NT$`/`MOP$`/`US$`/`CN¥`/`JP¥`/`AU$`/`A$`/`CA$`/`C$`/`NZ$`/`SG$`/`S$`/`MX$`/`R$`/`AR$`/`CL$`/`CO$`/`EC$`/`RD$`/`TT$`/`FJ$`/`BZ$`/`B$`/`J$`/`Kč`/`zł`）：
///   允许与数字紧贴或留空格；
/// - 字母三字码前缀（安全金融 ISO 代码如 `CNY`/`RMB`/`USD`/`EUR`/`GBP`/`JPY`/`HKD`/`TWD`/`MOP`/`KRW`/`SGD`/`AUD`/`CAD`/`NZD`/`CHF`/`THB`/`MYR`/`VND`/`IDR`/`INR`/`RUB`/`AED`/`SAR`/`BRL`/`MXN`/`ZAR`/`SEK`/`NOK`/`DKK`/`PLN`/`CZK`/`HUF`/`ILS`/`QAR`/`KWD`/`BHD`/`OMR`/`EGP`/`PKR`/`BDT`/`LKR`/`MMK`/`KHR`/`LAK`/`UAH`/`KZT`/`NGN`/`KES`/`ARS`/`CLP`/`COP`/`UYU`）：
///   必须全部大写且后跟空白符（避免与 `RM50`/`CAD2024`/`TOP 10`/`PHP 8`/`TRY 3` 等普通词或编号误冲突）。
pub fn strip_currency_input_prefix(s: &str) -> Option<(String, &str)> {
    // 1) 多字符无歧义符号前缀（最长优先）
    const MULTI_SYMS: &[(&str, &str)] = &[
        ("MOP$", "[$MOP$-1404]"),
        ("HK$", "[$HK$-C04]"),
        ("NT$", "[$NT$-404]"),
        ("US$", "$"),
        ("CN¥", "¥"),
        ("CN￥", "¥"),
        ("JP¥", "[$¥-411]"),
        ("JP￥", "[$¥-411]"),
        ("AU$", "[$A$-C09]"),
        ("CA$", "[$C$-1009]"),
        ("NZ$", "[$NZ$-1409]"),
        ("SG$", "[$S$-4809]"),
        ("MX$", "[$MX$-80A]"),
        ("AR$", "[$AR$-2C0A]"),
        ("CL$", "[$CL$-340A]"),
        ("CO$", "[$CO$-240A]"),
        ("EC$", "[$EC$]"),
        ("RD$", "[$RD$-1C0A]"),
        ("TT$", "[$TT$-2C09]"),
        ("FJ$", "[$FJ$]"),
        ("BZ$", "[$BZ$-2809]"),
        ("A$", "[$A$-C09]"),
        ("C$", "[$C$-1009]"),
        ("S$", "[$S$-4809]"),
        ("R$", "[$R$-416]"),
        ("B$", "[$B$-83E]"),
        ("J$", "[$J$-2009]"),
        ("Kč", "[$Kč-405] "),
        ("zł", "[$zł-415] "),
    ];
    for &(pfx, fmt_tok) in MULTI_SYMS {
        if let Some(rest) = s.strip_prefix(pfx) {
            return Some((fmt_tok.to_string(), rest));
        }
    }

    // 2) 单字符 Unicode 货币符号
    let mut chars = s.chars();
    if let Some(first) = chars.next() {
        let legacy_or_tok: Option<&'static str> = match first {
            '¥' | '￥' => Some("¥"),
            '$' => Some("$"),
            '€' => Some("€"),
            '£' => Some("£"),
            '₩' => Some("[$₩-412]"),
            '₹' => Some("[$₹-4009]"),
            '₽' => Some("[$₽-419]"),
            '฿' => Some("[$฿-41E]"),
            '₫' => Some("[$₫-42A]"),
            '₱' => Some("[$₱-3409]"),
            '₺' => Some("[$₺-41F]"),
            '₪' => Some("[$₪-40D]"),
            '₴' => Some("[$₴-422]"),
            '₦' => Some("[$₦-468]"),
            '৳' => Some("[$৳-845]"),
            '₵' => Some("[$₵]"),
            '₡' => Some("[$₡-140A]"),
            '₲' => Some("[$₲-3C0A]"),
            '₸' => Some("[$₸-43F]"),
            '₼' => Some("[$₼-42C]"),
            '₾' => Some("[$₾-437]"),
            '₮' => Some("[$₮-450]"),
            '₭' => Some("[$₭-454]"),
            '៛' => Some("[$៛-453]"),
            '֏' => Some("[$֏-42B]"),
            _ => None,
        };
        if let Some(tok) = legacy_or_tok {
            return Some((tok.to_string(), chars.as_str()));
        }
    }

    // 3) 大写安全 ISO 4217 三字码（必须后跟空白符，避免与英文单词/单元格列标/产品型号冲突）
    let bytes = s.as_bytes();
    if bytes.len() >= 4
        && bytes[0].is_ascii_uppercase()
        && bytes[1].is_ascii_uppercase()
        && bytes[2].is_ascii_uppercase()
        && bytes[3].is_ascii_whitespace()
    {
        let code = &s[..3];
        if is_safe_auto_parse_iso_code(code) {
            let norm = if code == "RMB" { "CNY" } else { code };
            return Some((format!("[${norm}] "), &s[3..]));
        }
    }

    // 4) `Rp ` (印尼盾，区分大小写 + 空白符)
    if let Some(rest) = s.strip_prefix("Rp") {
        if rest.starts_with(char::is_whitespace) {
            return Some(("[$Rp-421] ".to_string(), rest));
        }
    }

    None
}

fn is_safe_auto_parse_iso_code(code: &str) -> bool {
    matches!(
        code,
        "CNY" | "RMB" | "USD" | "EUR" | "GBP" | "JPY" | "HKD" | "TWD" | "MOP" | "KRW"
            | "SGD" | "AUD" | "CAD" | "NZD" | "CHF" | "THB" | "MYR" | "VND" | "IDR"
            | "INR" | "RUB" | "AED" | "SAR" | "BRL" | "MXN" | "ZAR" | "SEK" | "NOK"
            | "DKK" | "PLN" | "CZK" | "HUF" | "ILS" | "QAR" | "KWD" | "BHD" | "OMR"
            | "EGP" | "PKR" | "BDT" | "LKR" | "MMK" | "KHR" | "LAK" | "UAH" | "KZT"
            | "NGN" | "KES" | "ARS" | "CLP" | "COP" | "UYU" | "JOD" | "MAD" | "TND"
            | "RON" | "BGN" | "ISK" | "GHS" | "TZS" | "UGX" | "XAF" | "XOF" | "XPF"
            | "XCD" | "XDR" | "XAU" | "XAG"
    )
}

// ---------------------------------------------------------------------------
// 内部格式串解析小工具
// ---------------------------------------------------------------------------

fn section_at(fmt: &str, target: usize) -> Option<&str> {
    let mut in_quote = false;
    let mut in_bracket = false;
    let mut cur_idx = 0usize;
    let mut start = 0usize;
    let mut chars = fmt.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' if !in_bracket => in_quote = !in_quote,
            '\\' | '!' | '_' | '*' if !in_quote && !in_bracket => {
                let _ = chars.next();
            }
            '[' if !in_quote => in_bracket = true,
            ']' if !in_quote => in_bracket = false,
            ';' if !in_quote && !in_bracket => {
                if cur_idx == target {
                    return Some(&fmt[start..idx]);
                }
                cur_idx += 1;
                start = idx + 1;
            }
            _ => {}
        }
    }
    if cur_idx == target {
        Some(&fmt[start..])
    } else {
        None
    }
}

fn first_section(fmt: &str) -> &str {
    section_at(fmt, 0).unwrap_or(fmt)
}

fn second_section(fmt: &str) -> Option<&str> {
    section_at(fmt, 1)
}

fn third_section(fmt: &str) -> Option<&str> {
    section_at(fmt, 2)
}

fn detect_neg_style(fmt: &str) -> u8 {
    let Some(sec2) = second_section(fmt) else {
        return 0;
    };
    let low = sec2.to_ascii_lowercase();
    let is_red = low.contains("[red]");
    let has_parens = has_unquoted_char(sec2, '(') && has_unquoted_char(sec2, ')');
    let has_minus = has_unquoted_char(sec2, '-');
    match (is_red, has_parens, has_minus) {
        (true, true, _) => 3,
        (false, true, _) => 2,
        (true, false, true) => 1,
        (true, false, false) => 4,
        (false, false, _) => 0,
    }
}

fn detect_zero_mode(fmt: &str) -> u8 {
    let Some(sec3) = third_section(fmt) else {
        return 0;
    };
    let t = sec3.trim();
    if t == "\"-\"" || t == "-" {
        1
    } else if t.is_empty() || t == "\"\"" {
        2
    } else {
        0
    }
}

fn detect_pct_style(fmt: &str) -> u8 {
    let sec1 = first_section(fmt);
    let low1 = sec1.to_ascii_lowercase();
    let low2 = second_section(fmt).unwrap_or("").to_ascii_lowercase();
    if low1.contains("[red]") && (low2.contains("[color10]") || low2.contains("[green]")) {
        2
    } else if (low1.contains("[color10]") || low1.contains("[green]")) && low2.contains("[red]") {
        3
    } else if has_unquoted_char(sec1, '+') && !low2.is_empty() {
        1
    } else {
        0
    }
}

fn strip_quotes_and_brackets(sec: &str) -> String {
    let mut out = String::with_capacity(sec.len());
    let mut chars = sec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' | '_' | '*' => {
                let _ = chars.next();
            }
            '[' => {
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn has_unquoted_char(sec: &str, needle: char) -> bool {
    let mut chars = sec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                }
            }
            '\\' | '!' => {
                let _ = chars.next();
            }
            '[' => {
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            '_' => {
                if needle == '_' {
                    return true;
                }
                let _ = chars.next();
            }
            '*' => {
                if needle == '*' {
                    return chars.peek().is_some();
                }
                let _ = chars.next();
            }
            x if x == needle => return true,
            _ => {}
        }
    }
    false
}

fn has_scaling_comma(unquoted: &str) -> bool {
    let mut it = unquoted.chars().peekable();
    let mut after_digit = false;
    while let Some(c) = it.next() {
        match c {
            '0' | '#' | '?' => after_digit = true,
            ',' if after_digit => {
                while matches!(it.peek(), Some(&',')) {
                    let _ = it.next();
                }
                if !matches!(it.peek(), Some(&('0' | '#' | '?'))) {
                    return true;
                }
            }
            '.' => {}
            _ => after_digit = false,
        }
    }
    false
}

fn has_scientific_exp(unquoted: &str) -> bool {
    let bytes = unquoted.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if matches!(bytes[i], b'E' | b'e') && matches!(bytes[i + 1], b'+' | b'-') {
            return true;
        }
    }
    false
}

fn parse_decimals(sec: &str) -> Option<u8> {
    let stripped = strip_quotes_and_brackets(sec);
    let (_, after_dot) = stripped.split_once('.')?;
    let cnt = after_dot
        .chars()
        .take_while(|c| matches!(c, '0' | '#' | '?'))
        .count();
    Some(cnt.min(15) as u8)
}

fn extract_literal_prefix_and_suffix(sec: &str) -> String {
    let mut out = String::new();
    let mut chars = sec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for c2 in chars.by_ref() {
                    if c2 == '"' {
                        break;
                    }
                    out.push(c2);
                }
            }
            '\\' | '!' => {
                if let Some(c2) = chars.next() {
                    out.push(c2);
                }
            }
            '_' | '*' => {
                let _ = chars.next();
            }
            '[' => {
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
            }
            '0' | '#' | '?' | ',' | '.' | '@' => {}
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DateSystem, Value};
    use crate::style::{format_accounting_split, format_value};
    use std::collections::HashSet;

    #[test]
    fn iso_4217_catalog_is_unique_and_comprehensive() {
        assert!(CURRENCIES.len() >= 155, "应覆盖全部 ISO 4217 活跃币种，实际 {}", CURRENCIES.len());
        assert!(CURRENCIES[CURRENCY_NONE_IDX].is_none());
        assert_eq!(CURRENCIES[CURRENCY_CNY_IDX].code, "CNY");

        let mut seen = HashSet::new();
        for spec in CURRENCIES.iter().skip(1) {
            assert_eq!(spec.code.len(), 3, "非法 ISO 代码: {}", spec.code);
            assert!(
                spec.code.bytes().all(|b| b.is_ascii_uppercase()),
                "ISO 代码应全大写: {}",
                spec.code
            );
            assert!(
                seen.insert(spec.code),
                "重复的 ISO 币种代码: {}",
                spec.code
            );
            assert!(!spec.symbol.is_empty(), "{} 缺少符号", spec.code);
            assert!(!spec.zh_name.is_empty(), "{} 缺少中文名", spec.code);
            assert!(!spec.en_name.is_empty(), "{} 缺少英文名", spec.code);
        }
    }

    #[test]
    fn every_currency_formats_and_round_trips_cleanly() {
        let pos = Value::Number(12345.67);
        let neg = Value::Number(-12345.67);
        let zero = Value::Number(0.0);

        for (idx, spec) in CURRENCIES.iter().enumerate() {
            for mode in [CurrencyDisplayMode::Symbol, CurrencyDisplayMode::IsoCode] {
                if spec.is_none() && mode == CurrencyDisplayMode::IsoCode {
                    continue;
                }
                let expected_mode = if spec.is_none() {
                    CurrencyDisplayMode::Symbol
                } else if mode == CurrencyDisplayMode::IsoCode
                    && spec.symbol == spec.code
                    && spec.lcid.is_none()
                {
                    CurrencyDisplayMode::Symbol
                } else {
                    mode
                };
                let expected_marker = match mode {
                    CurrencyDisplayMode::Symbol => spec.symbol,
                    CurrencyDisplayMode::IsoCode => spec.code,
                };

                // 1) 货币格式（涵盖全部 4 种负数风格）
                for neg_style in 0..=3u8 {
                    let fmt = build_currency_format(idx, mode, spec.default_decimals, neg_style);
                    let out_pos = format_value(&pos, &fmt);
                    let out_neg = format_value(&neg, &fmt);
                    assert!(
                        !out_pos.is_empty() && !out_pos.contains("1933") && !out_pos.contains("E+"),
                        "{} {:?} neg={} 误渲染正数: fmt={fmt} -> {out_pos}",
                        spec.code,
                        mode,
                        neg_style
                    );
                    assert!(
                        !out_neg.is_empty() && !out_neg.contains("E+") && !out_neg.contains("E-"),
                        "{} {:?} neg={} 误渲染负数: fmt={fmt} -> {out_neg}",
                        spec.code,
                        mode,
                        neg_style
                    );
                    if !expected_marker.is_empty() {
                        assert!(
                            out_pos.contains(expected_marker),
                            "{} {:?} 缺少符号 {expected_marker}: fmt={fmt} -> {out_pos}",
                            spec.code,
                            mode
                        );
                    }
                    let insp = inspect_number_format(&fmt);
                    if spec.is_none() {
                        assert_eq!(insp.category, 1);
                    } else {
                        assert_eq!(insp.category, 2, "货币分类回显失败: {} fmt={fmt}", spec.code);
                        assert_eq!(insp.currency_idx, idx, "币种回显失败: {} fmt={fmt}", spec.code);
                        assert_eq!(
                            insp.currency_mode, expected_mode,
                            "显示模式回显失败: {} fmt={fmt}",
                            spec.code
                        );
                        assert_eq!(insp.decimals, spec.default_decimals);
                        assert_eq!(insp.neg_style, neg_style);
                    }
                }

                // 2) 会计专用格式（校验左右贴边拆分 + 零值横杠 + 回显）
                let acc_fmt = build_accounting_format(idx, mode, spec.default_decimals);
                let out_pos = format_value(&pos, &acc_fmt);
                let out_zero = format_value(&zero, &acc_fmt);
                assert!(
                    out_zero.contains('-'),
                    "{} {:?} 会计零值应含横杠: fmt={acc_fmt} -> {out_zero:?}",
                    spec.code,
                    mode
                );
                if !expected_marker.is_empty() {
                    assert!(
                        out_pos.contains(expected_marker),
                        "{} {:?} 会计正数缺少符号: fmt={acc_fmt} -> {out_pos:?}",
                        spec.code,
                        mode
                    );
                    let split = format_accounting_split(DateSystem::D1900, &pos, &acc_fmt)
                        .expect("会计格式应触发左右拆分");
                    assert!(
                        split.0.contains(expected_marker),
                        "{} {:?} 会计左段应包含符号: {:?}",
                        spec.code,
                        mode,
                        split
                    );
                    assert!(
                        split.2.contains("12,34"),
                        "{} {:?} 会计右段应包含金额: {:?}",
                        spec.code,
                        mode,
                        split
                    );
                }
                let insp = inspect_number_format(&acc_fmt);
                assert_eq!(insp.category, 3, "会计分类回显失败: {} fmt={acc_fmt}", spec.code);
                assert_eq!(insp.currency_idx, idx, "会计币种回显失败: {} fmt={acc_fmt}", spec.code);
                assert_eq!(
                    insp.currency_mode, expected_mode,
                    "会计显示模式回显失败: {} fmt={acc_fmt}",
                    spec.code
                );
                assert_eq!(insp.decimals, spec.default_decimals);
            }
        }
    }

    #[test]
    fn search_matches_symbol_code_chinese_region_and_english() {
        let hit_hk = search_indices("港币");
        assert_eq!(CURRENCIES[hit_hk[0]].code, "HKD");

        let hit_gbp = search_indices("£");
        assert_eq!(CURRENCIES[hit_gbp[0]].code, "GBP");

        let hit_aed = search_indices("迪拉姆");
        assert_eq!(CURRENCIES[hit_aed[0]].code, "AED");

        let hit_chf = search_indices("franc");
        assert!(hit_chf.iter().any(|&i| CURRENCIES[i].code == "CHF"));

        let hit_rmb = search_indices("RMB");
        assert_eq!(CURRENCIES[hit_rmb[0]].code, "CNY");
    }

    #[test]
    fn legacy_accounting_format_still_classifies_as_accounting() {
        let old = "_-* ¥#,##0.00_-;-* ¥#,##0.00_-;_-* \"-\"??_-;_-@_-";
        let insp = inspect_number_format(old);
        assert_eq!(insp.category, 3);
        assert_eq!(insp.currency_idx, CURRENCY_CNY_IDX);
        assert_eq!(insp.decimals, 2);

        let no_sym = "_-* #,##0.00_-;-* #,##0.00_-;_-* \"-\"??_-;_-@_-";
        let insp2 = inspect_number_format(no_sym);
        assert_eq!(insp2.category, 3);
        assert_eq!(insp2.currency_idx, CURRENCY_NONE_IDX);
    }
}
