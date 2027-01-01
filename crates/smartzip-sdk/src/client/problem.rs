use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Task,
    Group,
    Member,
    Destination,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextStep {
    ProvidePassword,
    SelectVolumes,
    SelectPayload,
    ChooseEncoding,
    Reopen,
    ReviewDestination,
    ReviewLimits,
    Upgrade,
    CheckSource,
    Retry,
    ScanDeeper,
    None,
}

/// Stable machine-readable category. Only a fixed safe message is displayed.
#[derive(Debug)]
pub struct ServiceFailure {
    pub category: String,
    pub phase: Phase,
    pub scope: Scope,
    pub next: NextStep,
    message: &'static str,
}
impl std::fmt::Display for ServiceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message)
    }
}
impl std::error::Error for ServiceFailure {}

pub(super) fn failure(category: &str) -> anyhow::Error {
    classify(category, Phase::Extracting, false)
}

pub(super) fn classify(category: &str, operation: Phase, member: bool) -> anyhow::Error {
    use NextStep::*;
    use Phase::*;
    use Scope::*;
    let (phase, scope, next) = match category {
        "protocol_mismatch" | "backend_protocol" | "backend_unavailable" => {
            (operation, Task, Upgrade)
        }
        "password_required" | "wrong_password" | "password_indeterminate" => {
            (CheckingPassword, Group, ProvidePassword)
        }
        "incomplete_volumes" | "ambiguous_volumes" => (CheckingVolumes, Group, SelectVolumes),
        "stale_catalog" => (ReadingCatalog, Group, Reopen),
        "needs_name_decision" => (ReadingCatalog, Group, ChooseEncoding),
        "ambiguous_payload" => (Detecting, Group, SelectPayload),
        "scan_incomplete" => (Detecting, Group, ScanDeeper),
        "not_found" => (Detecting, Group, CheckSource),
        "resource_limit" | "no_space" => (operation, Task, ReviewLimits),
        "output_conflict" | "name_too_long" => (Finalizing, Destination, ReviewDestination),
        "cancelled" => (operation, Task, Retry),
        "unsafe_path" => (operation, Group, None),
        _ => (operation, Group, CheckSource),
    };
    let message = match category {
        "password_required" => ArchivePassword::Required.message(),
        "wrong_password" => ArchivePassword::Wrong.message(),
        "password_indeterminate" => ArchivePassword::Indeterminate.message(),
        "not_found" => "未发现可识别的归档",
        "scan_incomplete" => "探测未覆盖全部内容，可选择深入扫描",
        "protocol_mismatch" => "SmartZip 协议版本不匹配，请同步升级",
        "stale_catalog" => "来源已变化，请重新打开归档",
        "ambiguous_payload" => "发现多个内嵌归档，请先选择载荷",
        "needs_name_decision" => "文件名编码需要确认",
        "incomplete_volumes" => "分卷不完整，请一起选择所有分卷",
        "ambiguous_volumes" => "分卷顺序不明确，请检查选择的文件",
        "corrupt_archive" => "压缩包损坏或下载不完整",
        "unsupported_method" | "unsupported_format" => "未发现可解压的归档或不支持此格式",
        "unsafe_path" => "压缩包包含不安全的路径或链接",
        "resource_limit" | "no_space" => "解压超出容量或成员数量限制",
        "backend_unavailable" => "SmartZip 解码器不可用",
        "permission_denied" => "SmartZip 无权读取来源或写入解压目录",
        "io" => "SmartZip 读写失败，请检查来源和解压目录",
        "name_too_long" => "解压后的文件名太长",
        "output_conflict" => "解压目录存在同名文件",
        "cancelled" => "解压已取消",
        _ => "SmartZip 未完成任务，请检查压缩包及可用空间",
    };
    let problem = ServiceFailure {
        category: category.into(),
        phase,
        scope: if member && scope == Group {
            Member
        } else {
            scope
        },
        next,
        message,
    };
    if let Some(password) = ArchivePassword::category(category) {
        anyhow::Error::new(password).context(problem)
    } else {
        problem.into()
    }
}

pub(super) fn check(report: &Report, success: bool, phase: Phase) -> Result<()> {
    let expected = if phase == Phase::Detecting {
        "detected"
    } else {
        "completed"
    };
    if success && report.status == expected && report.exit_code.unwrap_or(0) == 0 {
        return Ok(());
    }
    let member = |category: &str| {
        report.archive_results.iter().any(|a| {
            a.member_failures
                .iter()
                .any(|m| m.category.as_deref() == Some(category))
        })
    };
    // A generic backend summary must not hide a specific member challenge.
    let category = report
        .categories()
        .find(|c| *c == "incomplete_volumes")
        .or_else(|| {
            report
                .categories()
                .find(|c| ArchivePassword::category(c).is_some())
        })
        .or_else(|| {
            report
                .categories()
                .find(|c| !matches!(*c, "backend_error" | "unknown"))
        })
        .unwrap_or(if report.status == "not_found" {
            "not_found"
        } else {
            "backend_error"
        });
    Err(classify(category, phase, member(category)))
}
