//! 按名称找工作表。首尾空格是名称的一部分，「Data」和「Data 」可以同时存在。

/// 空串等于没有指定。只有空格的名称是明确指定的名称。
pub(crate) fn given(name: Option<&str>) -> Option<&str> {
    name.filter(|s| !s.is_empty())
}

/// 先按原文，再忽略大小写，最后才不计首尾空格。
/// 不计空格后有多张候选时返回 `None`，由调用方请用户写明完整名称。
pub(crate) fn find<'a, I>(names: I, wanted: &str) -> Option<usize>
where
    I: Iterator<Item = &'a str> + Clone,
{
    names
        .clone()
        .position(|name| name == wanted)
        .or_else(|| names.clone().position(|name| name.eq_ignore_ascii_case(wanted)))
        .or_else(|| {
            let wanted = wanted.trim();
            let mut close = names
                .enumerate()
                .filter(|(_, name)| !wanted.is_empty() && name.trim().eq_ignore_ascii_case(wanted));
            close.next().filter(|_| close.next().is_none()).map(|(i, _)| i)
        })
}
