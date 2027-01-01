//! 索引作业运行时状态（Phase 1/2）。
//!
//! 进程内防重入 + 取消标记：同一 PDF 同一时刻只允许一个索引工作线程；
//! 查询时补扫按 (pdf_id, page_number) 去重，避免搜索结果反复触发同一页。

use std::collections::HashSet;
use std::sync::Mutex;

#[derive(Default)]
pub struct IndexRuntime {
    /// 已占用槽位（含排队中与运行中）：保证同一 PDF 不重入
    active: Mutex<HashSet<i64>>,
    /// 已入队但尚未开始执行的任务
    queued: Mutex<HashSet<i64>>,
    cancelled: Mutex<HashSet<i64>>,
    supplement_active: Mutex<HashSet<(i64, i32)>>,
}

impl IndexRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// 尝试占用 PDF 的索引工作线程槽位；已有索引或单页补扫在跑时返回 false。
    pub fn try_begin(&self, pdf_id: i64) -> bool {
        // 补扫与全量索引互斥：否则补扫线程可能在索引收尾后写入旧页文本/索引条目。
        if self.has_active_supplement(pdf_id) {
            return false;
        }
        match self.active.lock() {
            Ok(mut set) => {
                if !set.insert(pdf_id) {
                    return false;
                }
                if let Ok(mut c) = self.cancelled.lock() {
                    c.remove(&pdf_id);
                }
                true
            }
            Err(_) => false,
        }
    }

    /// 该 PDF 是否有任一页补扫正在执行。
    pub fn has_active_supplement(&self, pdf_id: i64) -> bool {
        self.supplement_active
            .lock()
            .map(|set| set.iter().any(|(id, _)| *id == pdf_id))
            .unwrap_or(false)
    }

    pub fn finish(&self, pdf_id: i64) {
        if let Ok(mut set) = self.active.lock() {
            set.remove(&pdf_id);
        }
        if let Ok(mut q) = self.queued.lock() {
            q.remove(&pdf_id);
        }
        if let Ok(mut c) = self.cancelled.lock() {
            c.remove(&pdf_id);
        }
    }

    /// 标记任务已入队（仍占用 active 槽位，不可重复 start）。
    pub fn mark_queued(&self, pdf_id: i64) {
        if let Ok(mut q) = self.queued.lock() {
            q.insert(pdf_id);
        }
    }

    /// 调度器取出任务开始执行：从 queued 移入 running。
    pub fn mark_running(&self, pdf_id: i64) {
        if let Ok(mut q) = self.queued.lock() {
            q.remove(&pdf_id);
        }
    }

    pub fn is_queued(&self, pdf_id: i64) -> bool {
        self.queued
            .lock()
            .map(|q| q.contains(&pdf_id))
            .unwrap_or(false)
    }

    /// 请求取消；返回 false 表示该 PDF 当前没有活动任务。
    pub fn cancel(&self, pdf_id: i64) -> bool {
        let active = match self.active.lock() {
            Ok(set) => set.contains(&pdf_id),
            Err(_) => false,
        };
        if active {
            if let Ok(mut c) = self.cancelled.lock() {
                c.insert(pdf_id);
            }
        }
        active
    }

    pub fn is_cancelled(&self, pdf_id: i64) -> bool {
        self.cancelled
            .lock()
            .map(|c| c.contains(&pdf_id))
            .unwrap_or(false)
    }

    pub fn is_active(&self, pdf_id: i64) -> bool {
        self.active
            .lock()
            .map(|set| set.contains(&pdf_id))
            .unwrap_or(false)
    }

    /// 占用某页的补扫槽位；已有补扫在跑时返回 false。
    pub fn try_begin_supplement(&self, pdf_id: i64, page_number: i32) -> bool {
        self.supplement_active
            .lock()
            .map(|mut set| set.insert((pdf_id, page_number)))
            .unwrap_or(false)
    }

    pub fn finish_supplement(&self, pdf_id: i64, page_number: i32) {
        if let Ok(mut set) = self.supplement_active.lock() {
            set.remove(&(pdf_id, page_number));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_job_is_exclusive_per_pdf() {
        let rt = IndexRuntime::new();
        assert!(rt.try_begin(1));
        assert!(!rt.try_begin(1), "同一 PDF 不允许并发索引");
        assert!(rt.try_begin(2), "不同 PDF 互不阻塞");
        rt.finish(1);
        assert!(rt.try_begin(1));
    }

    #[test]
    fn supplement_and_main_job_are_mutually_exclusive() {
        let rt = IndexRuntime::new();
        assert!(rt.try_begin_supplement(1, 5));
        assert!(rt.has_active_supplement(1));
        assert!(!rt.try_begin(1), "补扫进行中不得启动主索引");
        assert!(!rt.try_begin_supplement(1, 5), "同一页补扫必须去重");
        rt.finish_supplement(1, 5);
        assert!(!rt.has_active_supplement(1));
        assert!(rt.try_begin(1));
    }

    #[test]
    fn cancel_only_affects_active_jobs() {
        let rt = IndexRuntime::new();
        assert!(!rt.cancel(9), "无活动任务时取消失败");
        assert!(rt.try_begin(9));
        assert!(rt.cancel(9));
        assert!(rt.is_cancelled(9));
        rt.finish(9);
        assert!(!rt.is_cancelled(9), "finish 必须清理取消标记");
    }
}
