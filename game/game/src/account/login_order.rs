use std::collections::HashMap;
use std::sync::Mutex;

/// 认证在账号许可外进行。只比较同时在途的同名登录，验证失败或丢弃的尝试不占用绑定。
#[derive(Default)]
pub(crate) struct LoginOrders(Mutex<HashMap<String, Order>>);

#[derive(Default)]
struct Order {
    issued: u64,
    latest_bound: u64,
    pending: usize,
}

pub(crate) struct LoginAttempt<'a> {
    orders: &'a LoginOrders,
    pub(crate) account: &'a str,
    sequence: u64,
}

impl LoginOrders {
    pub(crate) fn begin<'a>(&'a self, account: &'a str) -> LoginAttempt<'a> {
        let mut orders = self.0.lock().unwrap();
        let order = orders.entry(account.to_owned()).or_default();
        order.issued = order.issued.checked_add(1).expect("login order exhausted");
        order.pending += 1;
        LoginAttempt {
            orders: self,
            account,
            sequence: order.issued,
        }
    }
}

impl LoginAttempt<'_> {
    /// 在账号许可和会话映射锁内与绑定一起提交，不能由密码验证完成顺序决定归属。
    pub(crate) fn claim(&self) -> bool {
        let mut orders = self.orders.0.lock().unwrap();
        let order = orders.get_mut(self.account).unwrap();
        if self.sequence <= order.latest_bound {
            return false;
        }
        order.latest_bound = self.sequence;
        true
    }
}

impl Drop for LoginAttempt<'_> {
    fn drop(&mut self) {
        let mut orders = self.orders.0.lock().unwrap();
        let order = orders.get_mut(self.account).unwrap();
        order.pending -= 1;
        if order.pending == 0 {
            orders.remove(self.account);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_success_survives_reversed_completion_even_after_its_ticket_drops() {
        let orders = LoginOrders::default();
        let oldest = orders.begin("alice");
        let middle = orders.begin("alice");
        let newest = orders.begin("alice");
        assert!(newest.claim());
        drop(newest);
        assert!(!middle.claim());
        assert!(!oldest.claim());
        drop((middle, oldest));
        assert!(orders.0.lock().unwrap().is_empty());
        assert!(orders.begin("alice").claim());
    }

    #[test]
    fn failed_or_cancelled_attempts_do_not_supersede_a_verified_login() {
        let orders = LoginOrders::default();
        let first = orders.begin("first");
        let failed = orders.begin("first");
        let other = orders.begin("other");
        assert!(other.claim());
        drop(failed);
        assert!(first.claim());
        assert!(!first.claim());
        drop((first, other));
        assert!(orders.0.lock().unwrap().is_empty());
    }
}
