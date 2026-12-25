//! Keep backend diagnostics in the report, not in the task title.
use super::*;
pub(super) fn category_label(category: &str) -> Option<&'static str> {
    Some(match category {
        "wrong_password" => "密码不匹配",
        "password_required" | "password_indeterminate" => "需要正确的密码",
        "corrupt_archive" => "归档未通过完整性检查",
        "checksum_mismatch" => "校验值不符",
        "data_error" => "文件数据不完整",
        "unexpected_end" => "文件提前结束",
        "trailing_data" => "归档末尾有额外数据",
        "header_error" => "归档目录异常",
        "unsupported_method" => "不支持此压缩方法",
        "unsupported_format" | "not_archive" => "未识别出支持的归档格式",
        "permission_denied" => "没有读写权限",
        "no_space" => "目标磁盘剩余空间不足",
        "output_conflict" => "目标已存在或已改变，请重新预览路径",
        "incomplete_volumes" | "unavailable" => "缺少分卷或文件不可用",
        "ambiguous_volumes" => "请确认分卷组成和顺序",
        "unsafe_path" => "已拦截不安全的路径或链接",
        "resource_limit" => "达到资源限制，可调整设置后重试",
        "name_too_long" => "文件名过长",
        "invalid_member" => "原归档或选中的项目已更改",
        "backend_protocol" | "backend_unavailable" => "归档处理程序无法运行",
        "unchecked" => "未完成校验",
        "io" => "读写失败",
        _ => return None,
    })
}
impl JobDetail {
    pub fn extraction_summary(&self) -> Option<String> {
        let Self::Extract(result) = self else {
            return None;
        };
        let mut failed = 0;
        let mut written = 0;
        let mut reused = 0;
        let mut cause = None;
        for a in &result.archive_results {
            failed += a.member_failures.len();
            written += a.written;
            reused += a.incremental;
            if cause.is_none() {
                cause = a.error_category.as_deref().and_then(category_label);
            }
        }
        if failed == 0 {
            return cause.map(str::to_owned);
        }
        let mut pieces = Vec::with_capacity(3);
        if written != 0 {
            pieces.push(format!("已写入 {written} 项"));
        }
        if reused != 0 {
            pieces.push(format!("复用 {reused} 项"));
        }
        pieces.push(format!("{failed} 项未提取"));
        Some(pieces.join(" · "))
    }

    pub fn recoverable(&self) -> bool {
        matches!(self,Self::Extract(result) if result.archive_results.iter().any(|a|{
            matches!(a.error_category.as_deref(),Some("corrupt_archive"|"incomplete_volumes"|"ambiguous_volumes"))
                ||a.member_failures.iter().any(|f|matches!(f.category.as_str(),"checksum_mismatch"|"data_error"|"unexpected_end"))
        }))
    }
}
