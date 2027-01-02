//! st-cli 评测题集：50 条通用软件工程语义召回锚 + 5 条时间锚 + 外部/示例 JSONL 题集载入。

use serde_json::Value;

use crate::die;
use crate::i18n::t;

/// 基础语义召回评测题集（50 题 × {vector,bm25,hybrid} Recall@k）
pub(crate) const EVAL_QUESTIONS: &[(&str, &str, &[&str])] = &[
    ("A1", "代码评审流水线默认检查哪些架构与安全守卫规则？", &["守卫", "配置", "缓存", "幂等"]),
    ("A2", "第三方服务网关对接时的限流退避参数是如何配置的？", &["限流", "退避"]),
    ("A3", "核心索引模块 index-engine 的设计约束与演进要点？", &["索引", "index"]),
    ("A4", "异步通知推送链路包含哪些环节，哪里曾出现过堆积？", &["异步", "推送"]),
    ("A5", "外部插件数据映射 mapping 校验发现了哪些常见缺陷？", &["mapping", "映射"]),
    ("B1", "核心配置加载逻辑重构后为什么曾引发启动异常？", &["配置", "启动"]),
    ("B2", "时间窗参数调整时容易漏同步哪个关联分片上限配置？", &["时间窗", "分片"]),
    ("B3", "消息类型路由守卫曾经在边界条件下误拦截了哪些流量？", &["路由", "守卫"]),
    ("B4", "分布式防重锁在异常分支提前退出时存在什么隐患？", &["防重锁", "异常"]),
    ("B5", "工单 TICKET-1042 对应的权限校验边界修复是什么？", &["TICKET-1042"]),
    ("C1", "写数据库后刷缓存并触发下游同步链路有哪些典型时序坑？", &["缓存", "TTL", "updated_at"]),
    ("C2", "公共基础库 core-lib 边界拆分有哪些典型争议案例？", &["core-lib"]),
    ("C3", "属于多配置项交叉一致性校验失效的问题有哪些？", &["配置", "校验"]),
    ("C4", "外部 API 集成在限流重试与异常降级上踩过哪些坑？", &["限流", "退避"]),
    ("C5", "历史上过滤守卫逻辑误伤正常流量的共同教训是什么？", &["守卫", "白名单"]),
    ("C6", "哪些高危评审问题已经沉淀为长期有效规则？", &["高危", "规则"]),
    ("D1", "近期高危缺陷主要集中在哪些服务模块与改动类型？", &["高危", "模块"]),
    ("D2", "本周工作记忆自动萃取新增了哪些核心结论？", &["萃取", "结论"]),
    ("D3", "慢查询与全表扫描类问题主要出现在哪些索引设计上？", &["慢SQL", "索引"]),
    ("D4", "任务状态机模块有哪些历史演进与并发竞态风险点？", &["状态机", "并发"]),
    ("E1", "最近一次架构评审暴露了哪些关键稳定性问题？", &["评审", "稳定性"]),
    ("E2", "近期知识库总结的高频最佳实践条目有哪些？", &["最佳实践", "条目"]),
    ("E3", "最新归档的开发变更记录涉及哪个核心模块？", &["归档", "模块"]),
    ("E4", "前端多选状态被表单默认值意外覆盖是怎么修复的？", &["多选", "覆盖"]),
    ("E5", "主从数据库复制延迟导致旧值写回覆盖的避坑规则？", &["主从", "延迟"]),
    ("E6", "RPC 异步调用未设置取消超时引发线程池耗尽的规范？", &["RPC", "线程池"]),
    ("E7", "规则引擎最长前缀匹配优先级是怎么规定的？", &["优先级", "匹配"]),
    ("E8", "熔断触发后的降级兜底策略有哪些硬性要求？", &["熔断", "兜底"]),
    ("E9", "跨时区日期边界计算导致策略首日未生效的修复要点？", &["时区", "边界"]),
    ("E10", "全量缓存重建与实时写入冲突应该如何加锁隔离？", &["全量", "隔离"]),
    ("F1", "TTL 短缓存窗口期内下游读取到陈旧数据的时序原因？", &["TTL", "陈旧"]),
    ("F2", "批量更新未刷新 updated_at 时间戳引发增量同步漏推？", &["updated_at", "增量"]),
    ("F3", "富文本表格单元格输出必须做哪种 XSS 转义处理？", &["XSS", "转义"]),
    ("F4", "客户端重置表单为什么不能直接覆盖用户既有选项？", &["表单", "覆盖"]),
    ("F5", "缓存键格式变更未双写兼容导致限流状态短暂失效？", &["缓存键", "限流"]),
    ("F6", "异步 Future 丢弃未设超时回调引起的句柄泄漏治理？", &["超时", "泄漏"]),
    ("F7", "写后紧接强一致性读取必须路由到主库而非只读副本", &["主库", "一致性"]),
    ("F8", "规则表多维度匹配时精确键优先于通配符回退", &["规则", "通配符"]),
    ("F9", "服务间日志时间戳统一使用 UTC ISO-8601 格式", &["UTC", "时间戳"]),
    ("F10", "多维度配额限流桶的复合键设计与清理策略", &["配额", "复合键"]),
    ("F11", "触发熔断降级时应直接返回兜底响应而非继续重试上游", &["熔断", "兜底"]),
    ("F12", "聚合汇总表唯一键冲突在并发重放时的幂等处理", &["唯一键", "幂等"]),
    ("F13", "高并发推送削峰如何通过批量聚合窗口平抑毛刺？", &["削峰", "聚合"]),
    ("F14", "局部元数据变更未触发下游增量索引更新的常见盲区", &["增量", "索引"]),
    ("F15", "核心数值与高精度计算服务的精度舍入约定", &["精度", "舍入"]),
    ("F16", "多模型路由栈支持云端与本地推理平滑回退的配置方式", &["模型", "路由"]),
    ("F17", "服务监控指标按环境、租户与端点多维分组的命名规范", &["监控", "分组"]),
    ("F18", "存量技术债分批治理与自动化回归验证流程", &["技术债", "回归"]),
    ("F19", "移除过度复杂状态机后改为显式幂等检查的简化案例", &["简化", "幂等"]),
    ("F20", "接口实现类重构时保留显式契约注解的静态检查要求", &["注解", "检查"]),
];

/// 时间锚题集（kind="temporal"）：验证时间窗口加成与跨期孪生 decoy 剔除能力
pub(crate) const EVAL_QUESTIONS_TEMPORAL: &[(&str, &str, &[&str], &[&str])] = &[
    ("T6", "9月5日 TICKET-101 缓存刷新方案评审指出了什么问题？",
     &["codereview-2026-09-05-a1", "codereview-2026-09-05-b2"],
     &["codereview-2026-08-20-decoy"]),
    ("PF", "9月3日 TICKET-102 限流器改造的最终评审结论是什么？",
     &["codereview-2026-09-03-rate"],
     &["gitlog-2026-08-18-old1", "gitlog-2026-08-19-old2"]),
    ("PG", "9月8日关于分布式时区边界问题的修复方式是什么？",
     &["codereview-2026-09-08-tz"],
     &["rule-2026-08-01-legacy"]),
    ("S8", "2月9日 TICKET-201 提交修复了什么边界异常？",
     &["gitlog-2026-02-09-fix"],
     &["gitlog-2026-02-06-twin", "gitlog-2026-02-01-other"]),
    ("S9", "2月6日 TICKET-201 提交的前置尝试改了什么？",
     &["gitlog-2026-02-06-twin"],
     &["gitlog-2026-02-09-fix", "gitlog-2026-02-01-other"]),
];

/// 评测题统一结构（基础 50 题与示例/外部 JSONL 题集共用）
pub(crate) struct EvalQ {
    pub(crate) id: String,
    pub(crate) question: String,
    pub(crate) keywords: Vec<String>,
    pub(crate) space: String,
    pub(crate) decoy: Vec<String>,
    pub(crate) kind: String,
    pub(crate) search_kind: String,
    pub(crate) decoy_present: bool,
    pub(crate) decoy_invalid: bool,
}

pub(crate) fn eval_q_50() -> Vec<EvalQ> {
    let mut qs: Vec<EvalQ> = EVAL_QUESTIONS.iter().map(|(id, q, ks)| EvalQ {
        id: id.to_string(),
        question: q.to_string(),
        keywords: ks.iter().map(|s| s.to_string()).collect(),
        space: String::new(),
        decoy: vec![],
        kind: "anchor".into(),
        search_kind: String::new(),
        decoy_present: false,
        decoy_invalid: false,
    }).collect();
    qs.extend(EVAL_QUESTIONS_TEMPORAL.iter().map(|(id, q, ks, ds)| EvalQ {
        id: id.to_string(),
        question: q.to_string(),
        keywords: ks.iter().map(|s| s.to_string()).collect(),
        space: String::new(),
        decoy: ds.iter().map(|s| s.to_string()).collect(),
        kind: "temporal".into(),
        search_kind: String::new(),
        decoy_present: true,
        decoy_invalid: false,
    }));
    qs
}

/// 载入开源示例评测集（支持运行时通过 ST_EVAL_FILE 环境变量指向自建 JSONL 题集）
pub(crate) fn eval_q_150() -> Vec<EvalQ> {
    parse_eval_questions(&eval_source())
}

pub(crate) fn eval_source() -> String {
    const SAMPLE_EVALSET_JSONL: &str = include_str!("../../../docs/evals/sample-evalset.jsonl");
    let external = std::env::var("ST_EVAL_FILE").ok()
        .filter(|p| !p.trim().is_empty())
        .map(|p| std::fs::read_to_string(p).unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to read ST_EVAL_FILE", "读取 ST_EVAL_FILE 失败")))));
    external.unwrap_or_else(|| SAMPLE_EVALSET_JSONL.to_owned())
}

pub(crate) fn parse_eval_questions(src: &str) -> Vec<EvalQ> {
    src.lines().filter(|l| !l.trim().is_empty()).map(|l| {
        let v: Value = serde_json::from_str(l).unwrap_or_else(|e| die(&format!("{}: {e}", t("Failed to parse question set JSONL", "题集 JSONL 解析失败"))));
        let (decoy, present, invalid) = match v.get("decoy") {
            None => (vec![], false, false),
            Some(Value::Null) => (vec![], true, false),
            Some(Value::String(s)) => (vec![s.clone()], true, false),
            Some(Value::Array(xs)) => (xs.iter().filter_map(|x| x.as_str().map(String::from)).collect(), true, false),
            Some(_) => (vec![], true, true),
        };
        EvalQ {
            id: v["id"].as_str().unwrap_or_default().to_string(),
            question: v["question"].as_str().unwrap_or_default().to_string(),
            keywords: v["keywords"].as_array().map(|a| a.iter().filter_map(|k| k.as_str().map(String::from)).collect()).unwrap_or_default(),
            space: v["space"].as_str().unwrap_or_default().to_string(),
            decoy,
            kind: v["type"].as_str().unwrap_or("unknown").to_string(),
            search_kind: v["search_kind"].as_str().unwrap_or_default().trim().to_string(),
            decoy_present: present,
            decoy_invalid: invalid,
        }
    }).collect()
}
