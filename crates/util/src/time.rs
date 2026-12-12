use std::time::Duration;

pub fn duration_alt_display(duration: Duration) -> String {
    let hours = duration.as_secs() / 3600;
    let minutes = (duration.as_secs() % 3600) / 60;
    let seconds = duration.as_secs() % 60;

    if hours > 0 {
        format!("{hours}小时 {minutes}分 {seconds}秒")
    } else if minutes > 0 {
        format!("{minutes}分 {seconds}秒")
    } else {
        format!("{seconds}秒")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_duration_alt_display() {
        use duration_alt_display as f;
        assert_eq!("0秒", f(Duration::from_secs(0)));
        assert_eq!("59秒", f(Duration::from_secs(59)));
        assert_eq!("1分0秒", f(Duration::from_secs(60)));
        assert_eq!("10分0秒", f(Duration::from_secs(600)));
        assert_eq!("1小时0分0秒", f(Duration::from_secs(3600)));
        assert_eq!("3小时2分1秒", f(Duration::from_secs(3600 * 3 + 60 * 2 + 1)));
        assert_eq!("23小时59分59秒", f(Duration::from_secs(3600 * 24 - 1)));
        assert_eq!("100小时0分0秒", f(Duration::from_secs(3600 * 100)));
    }
}
