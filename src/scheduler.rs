// This code is pretty horrible.  I am sorry.

mod idle_detector;
pub mod plugins;

use super::config::Config;
use idle_detector::IdleDetector;
use plugins::{CanBreak, Plugin};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const VISIBLE_COUNTDOWN: Duration = Duration::from_secs(5 * 60);
const DEFERRED_BREAK_WAIT: Duration = Duration::from_secs(10 * 60);

#[derive(Copy, Clone, Debug)]
pub enum Msg {
    Start,
}

pub struct Plugins(Vec<Box<dyn Plugin>>);

impl Plugins {
    fn new(config: &Config) -> Result<Self, ()> {
        let window_title_plugin = plugins::WindowTitles::new(config)?;
        let google_calendar_plugin = plugins::GoogleCalendar::new(config)?;
        let all_plugins: Vec<Box<dyn Plugin>> = vec![
            Box::new(window_title_plugin),
            Box::new(google_calendar_plugin),
        ];
        Ok(Self(all_plugins))
    }

    fn can_break_now(
        &self,
    ) -> (Option<CanBreak>, Vec<Box<dyn std::error::Error>>) {
        fn f(
            (opt_old_can_break, mut err_accum): (
                Option<CanBreak>,
                Vec<Box<dyn std::error::Error>>,
            ),
            plugin: &dyn Plugin,
        ) -> (Option<CanBreak>, Vec<Box<dyn std::error::Error>>) {
            let res_can_break = plugin.can_break_now();
            match res_can_break {
                Err(err) => {
                    err_accum.push(err);
                    (opt_old_can_break, err_accum)
                }
                Ok(can_break) => {
                    let new_can_break = opt_old_can_break
                        .map_or(can_break, |old_can_break| {
                            can_break.combine(old_can_break)
                        });
                    (Some(new_can_break), err_accum)
                }
            }
        }

        // TODO: I probably want to parallelize calling can_break_now()
        // for each of the plugins, because they may take a non-trivial
        // amount of time deciding whether or not to break.
        self.iter()
            .fold((None, vec![]), |accum, plugin| f(accum, plugin))
    }
}

impl std::ops::Deref for Plugins {
    type Target = [Box<dyn Plugin>];

    fn deref(&self) -> &[Box<dyn Plugin>] {
        &self.0
    }
}

enum State {
    CountDownToBreak,
    Paused,
    WaitingForBreakEnd,
}

pub struct Scheduler {
    idle_detection_enabled: Arc<AtomicBool>,
    sender: glib::Sender<super::Msg>,
    plugins: Plugins,
    time_until_break: Duration,
    break_ending_receiver: Receiver<Msg>,
    restart_wait_time_receiver: Receiver<InnerMsg>,
    state: State,
}

enum WaitUntilBreakResult {
    FinishedWaiting,
    Paused,
}

impl Scheduler {
    pub fn new(
        config: &Config,
        idle_detection_enabled: Arc<AtomicBool>,
        sender: glib::Sender<super::Msg>,
        break_ending_receiver: Receiver<Msg>,
        restart_wait_time_receiver: Receiver<InnerMsg>,
    ) -> Result<Self, ()> {
        Ok(Self {
            idle_detection_enabled,
            sender,
            plugins: Plugins::new(&config)?,
            time_until_break: Duration::from_secs(
                config.settings.seconds_between_breaks.into(),
            ),
            break_ending_receiver,
            restart_wait_time_receiver,
            state: State::CountDownToBreak,
        })
    }

    pub fn run(
        config: &Config,
        sender: glib::Sender<super::Msg>,
    ) -> (Sender<Msg>, Sender<InnerMsg>) {
        let (sched_break_ending_sender, sched_break_ending_receiver) =
            channel();
        let (restart_wait_time_sender, restart_wait_time_receiver) = channel();
        let config_clone = config.clone();
        let idle_detection_enabled =
            Arc::new(AtomicBool::new(config.settings.idle_detection_enabled));
        let idle_detection_enabled_clone = idle_detection_enabled.clone();
        std::thread::spawn(move || {
            // TODO: Need to actually handle this error.
            let mut sched = Self::new(
                &config_clone,
                idle_detection_enabled_clone,
                sender,
                sched_break_ending_receiver,
                restart_wait_time_receiver,
            )
            .expect("Could not initialize plugins.");
            println!("Scheduler initialized plugins");
            sched.run_loop();
        });
        let config_clone = config.clone();
        let restart_wait_time_sender_clone = restart_wait_time_sender.clone();
        std::thread::spawn(move || {
            IdleDetector::run(
                &config_clone,
                &idle_detection_enabled,
                restart_wait_time_sender_clone,
            );
        });
        (sched_break_ending_sender, restart_wait_time_sender)
    }

    fn run_loop(&mut self) -> ! {
        loop {
            match self.state {
                State::CountDownToBreak => {
                    let wait_until_break_result = self.wait_until_break();
                    match wait_until_break_result {
                        WaitUntilBreakResult::FinishedWaiting => {
                            self.state = State::WaitingForBreakEnd;
                        }
                        WaitUntilBreakResult::Paused => {
                            self.state = State::Paused;
                        }
                    }
                }
                State::Paused | State::WaitingForBreakEnd => {
                    // Wait for a message signalling a break ending or a pause ending.
                    println!("Scheduler currently waiting for a message signaling either a break or a pause ending.");
                    let msg = self
                        .break_ending_receiver
                        .recv()
                        .expect("Error receiving value in Scheduler.");

                    match msg {
                        Msg::Start => {
                            self.state = State::CountDownToBreak;
                        }
                    }
                }
            }
        }
    }

    fn plugins_allow_break(&self) -> bool {
        let (can_break, errors) = self.plugins.can_break_now();
        if !errors.is_empty() {
            println!("There have been some errors from our plugins:");
            for error in errors {
                println!("{}", error);
            }
            return false;
        }
        can_break
            .expect("If there are no errors, then we should always get a response to can_break")
            .into_bool()
    }

    fn wait_until_break(&mut self) -> WaitUntilBreakResult {
        let mut wait_time = self.time_until_break;
        loop {
            match self.send_msgs_while_waiting(wait_time) {
                WaitingResult::Finished => {
                    println!("Scheduler successfully finished sleeping, checking if it can break now...");
                    if self.plugins_allow_break() {
                        println!("Scheduler realized it was able to break, so sending a message.");
                        self.sender.send(super::Msg::StartBreak).expect(
                            "TODO: figure out what to do about channels potentially failing",
                        );
                        return WaitUntilBreakResult::FinishedWaiting;
                    }
                    println!("Could not break right now, so sleeping again...");
                    wait_time = self.time_until_break;
                }
                WaitingResult::Deferred => {
                    wait_time = DEFERRED_BREAK_WAIT;
                }
                WaitingResult::NeedToRestart => {
                    println!("Scheduler got a message to restart sleeping again, probably because X has been idle...");
                    wait_time = self.time_until_break;
                }
                WaitingResult::Paused => return WaitUntilBreakResult::Paused,
            }
        }
    }

    fn send_msgs_while_waiting(
        &mut self,
        wait_time: Duration,
    ) -> WaitingResult {
        self.sender.send(super::Msg::ResetSysTrayIcon).expect(
            "TODO: figure out what to do about channels potentially failing",
        );
        let mut remaining_time = wait_time;
        let mut checked_countdown = false;
        for period in create_periods_to_send_time_left_message(wait_time) {
            let opt_time_to_sleep = remaining_time.checked_sub(period);
            println!("In send_msgs_while_waiting loop for period {:?}, remaining_time: {:?}, time_to_sleep: {:?}", period, remaining_time, opt_time_to_sleep);
            match opt_time_to_sleep {
                None => {
                    // This happens when the periods to send the time-left message are greater than
                    // the remaining time.  We can just skip this.
                }
                Some(time_to_sleep) => {
                    let res = self
                        .restart_wait_time_receiver
                        .recv_timeout(time_to_sleep);
                    match res {
                        Ok(InnerMsg::HasBeenIdle) => {
                            println!(
                                "\tIn send_msgs_while_waiting loop for period {:?}, remaining_time: {:?}, time_to_sleep: {:?}, got HasBeenIdle message",
                                period, remaining_time, opt_time_to_sleep);

                            if self
                                .idle_detection_enabled
                                .load(Ordering::Relaxed)
                            {
                                return WaitingResult::NeedToRestart;
                            }
                            continue;
                        }
                        Ok(InnerMsg::Pause) => {
                            println!("\tIn send_msgs_while_waiting loop for period {:?}, remaining_time: {:?}, time_to_sleep: {:?}, got Pause message",
                                period, remaining_time, opt_time_to_sleep);
                            return WaitingResult::Paused;
                        }
                        Ok(InnerMsg::EnableIdleDetector) => {
                            println!("\tIn send_msgs_while_waiting loop for period {:?}, remaining_time: {:?}, time_to_sleep: {:?}, got EnableIdleDetector message",
                                period, remaining_time, opt_time_to_sleep);

                            self.idle_detection_enabled
                                .store(true, Ordering::Relaxed);
                        }
                        Ok(InnerMsg::DisableIdleDetector) => {
                            println!("\tIn send_msgs_while_waiting loop for period {:?}, remaining_time: {:?}, time_to_sleep: {:?}, got DisableIdleDetector message",
                                period, remaining_time, opt_time_to_sleep);

                            self.idle_detection_enabled
                                .store(false, Ordering::Relaxed);
                        }
                        Err(_) => {
                            println!("\tIn send_msgs_while_waiting loop for period {:?}, remaining_time: {:?}, time_to_sleep: {:?}, timeout no message",
                                period, remaining_time, opt_time_to_sleep);
                        }
                    }

                    // A meeting can start after this check, so the scheduler
                    // still checks the plugins again when the wait ends.
                    if !checked_countdown && period <= VISIBLE_COUNTDOWN {
                        // An immediate deadline needs the final check only.
                        if period == Duration::from_secs(0) {
                            continue;
                        }
                        if !self.plugins_allow_break() {
                            return WaitingResult::Deferred;
                        }
                        checked_countdown = true;
                    }
                    self.sender
                        .send(super::Msg::TimeRemainingBeforeBreak(period))
                        .expect("TODO: figure out what to do about channels potentially failing");
                    remaining_time -= time_to_sleep;
                }
            }
        }

        WaitingResult::Finished
    }
}

enum WaitingResult {
    Finished,
    Deferred,
    NeedToRestart,
    Paused,
}

pub enum InnerMsg {
    Pause,
    HasBeenIdle,
    EnableIdleDetector,
    DisableIdleDetector,
}

fn create_periods_to_send_time_left_message(
    time_between_breaks: Duration,
) -> Vec<Duration> {
    let mut periods = vec![];
    let secs_between_breaks = time_between_breaks.as_secs();
    let mins_between_breaks = secs_between_breaks / 60;

    for min in (1..=mins_between_breaks).rev() {
        periods.push(Duration::from_secs(min * 60));
    }

    for sec in (0..=59).rev() {
        periods.push(Duration::from_secs(sec));
    }

    periods
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::Msg as AppMsg;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    struct FakePlugin<F>(F);

    impl<F> Plugin for FakePlugin<F>
    where
        F: Fn() -> Result<CanBreak, Box<dyn std::error::Error>>,
    {
        fn can_break_now(
            &self,
        ) -> Result<CanBreak, Box<dyn std::error::Error>> {
            (self.0)()
        }

        fn name(&self) -> String {
            "test".into()
        }
    }

    fn fake_scheduler(
        time: Duration,
        plugin: impl Plugin + 'static,
        controls: Receiver<InnerMsg>,
    ) -> (Scheduler, glib::Receiver<AppMsg>) {
        let (sender, messages) =
            glib::MainContext::channel(glib::source::PRIORITY_DEFAULT);
        let (_, break_ending_receiver) = channel();
        (
            Scheduler {
                idle_detection_enabled: Arc::new(AtomicBool::new(true)),
                sender,
                plugins: Plugins(vec![Box::new(plugin)]),
                time_until_break: time,
                break_ending_receiver,
                restart_wait_time_receiver: controls,
                state: State::CountDownToBreak,
            },
            messages,
        )
    }

    fn observe_tray<T>(
        messages: glib::Receiver<AppMsg>,
        run: impl FnOnce() -> T,
    ) -> (T, Vec<AppMsg>) {
        let context = glib::MainContext::new();
        assert!(context.acquire());
        let recorded = Rc::new(RefCell::new(Vec::new()));
        let output = recorded.clone();
        messages.attach(Some(&context), move |message| {
            output.borrow_mut().push(message);
            glib::source::Continue(true)
        });
        let result = run();
        while context.pending() {
            context.iteration(false);
        }
        context.release();
        let messages = std::mem::take(&mut *recorded.borrow_mut());
        (result, messages)
    }

    #[test]
    fn veto_or_plugin_error_defers_before_displaying_countdown() {
        for &response in &[Ok(CanBreak::No), Err("synthetic plugin failure")] {
            let (_control, controls) = channel();
            let time = Duration::from_secs(60);
            let (mut scheduler, messages) = fake_scheduler(
                time,
                FakePlugin(move || response.map_err(Into::into)),
                controls,
            );
            let (result, messages) = observe_tray(messages, || {
                scheduler.send_msgs_while_waiting(time)
            });
            assert!(matches!(result, WaitingResult::Deferred));
            assert!(matches!(messages.as_slice(), [AppMsg::ResetSysTrayIcon]));
        }
    }

    #[test]
    fn still_checks_at_deadline_without_checking_each_tick() {
        let calls = Rc::new(Cell::new(0));
        let plugin_calls = calls.clone();
        let (control, controls) = channel();
        let time = Duration::from_secs(2);
        let (mut scheduler, messages) = fake_scheduler(
            time,
            FakePlugin(move || {
                plugin_calls.set(plugin_calls.get() + 1);
                if plugin_calls.get() == 1 {
                    Ok(CanBreak::Yes)
                } else {
                    control.send(InnerMsg::Pause).unwrap();
                    Ok(CanBreak::No)
                }
            }),
            controls,
        );
        let (result, messages) =
            observe_tray(messages, || scheduler.wait_until_break());
        assert!(matches!(result, WaitUntilBreakResult::Paused));
        assert_eq!(calls.get(), 2);
        assert!(messages.iter().any(|message| matches!(message, AppMsg::TimeRemainingBeforeBreak(time) if *time == Duration::from_secs(1))));
        assert!(!messages
            .iter()
            .any(|message| matches!(message, AppMsg::StartBreak)));
    }

    #[test]
    fn immediate_deadline_checks_plugins_without_displaying_a_countdown() {
        let calls = Rc::new(Cell::new(0));
        let plugin_calls = calls.clone();
        let (control, controls) = channel();
        let (mut scheduler, messages) = fake_scheduler(
            Duration::from_secs(0),
            FakePlugin(move || {
                plugin_calls.set(plugin_calls.get() + 1);
                control.send(InnerMsg::Pause).unwrap();
                Ok(CanBreak::No)
            }),
            controls,
        );
        let (result, messages) =
            observe_tray(messages, || scheduler.wait_until_break());
        assert!(matches!(result, WaitUntilBreakResult::Paused));
        assert_eq!(calls.get(), 1);
        assert!(messages
            .iter()
            .all(|message| matches!(message, AppMsg::ResetSysTrayIcon)));
    }

    #[test]
    fn pause_and_idle_restart_do_not_run_precheck() {
        let time = Duration::from_secs(60);
        for message in vec![InnerMsg::Pause, InnerMsg::HasBeenIdle] {
            let paused = matches!(message, InnerMsg::Pause);
            let (control, controls) = channel();
            control.send(message).unwrap();
            let (mut scheduler, _messages) = fake_scheduler(
                time,
                FakePlugin(|| panic!("plugin must not run")),
                controls,
            );
            assert!(match scheduler.send_msgs_while_waiting(time) {
                WaitingResult::Paused => paused,
                WaitingResult::NeedToRestart => !paused,
                _ => false,
            });
        }
    }

    #[test]
    fn test_periods_to_send_time_left_message() {
        let res = create_periods_to_send_time_left_message(
            Duration::from_secs(5 * 60),
        );

        let periods_to_send_time_left_message_expected = vec![
            Duration::from_secs(60 * 5),
            Duration::from_secs(60 * 4),
            Duration::from_secs(60 * 3),
            Duration::from_secs(60 * 2),
            Duration::from_secs(60),
            Duration::from_secs(59),
            Duration::from_secs(58),
            Duration::from_secs(57),
            Duration::from_secs(56),
            Duration::from_secs(55),
            Duration::from_secs(54),
            Duration::from_secs(53),
            Duration::from_secs(52),
            Duration::from_secs(51),
            Duration::from_secs(50),
            Duration::from_secs(49),
            Duration::from_secs(48),
            Duration::from_secs(47),
            Duration::from_secs(46),
            Duration::from_secs(45),
            Duration::from_secs(44),
            Duration::from_secs(43),
            Duration::from_secs(42),
            Duration::from_secs(41),
            Duration::from_secs(40),
            Duration::from_secs(39),
            Duration::from_secs(38),
            Duration::from_secs(37),
            Duration::from_secs(36),
            Duration::from_secs(35),
            Duration::from_secs(34),
            Duration::from_secs(33),
            Duration::from_secs(32),
            Duration::from_secs(31),
            Duration::from_secs(30),
            Duration::from_secs(29),
            Duration::from_secs(28),
            Duration::from_secs(27),
            Duration::from_secs(26),
            Duration::from_secs(25),
            Duration::from_secs(24),
            Duration::from_secs(23),
            Duration::from_secs(22),
            Duration::from_secs(21),
            Duration::from_secs(20),
            Duration::from_secs(19),
            Duration::from_secs(18),
            Duration::from_secs(17),
            Duration::from_secs(16),
            Duration::from_secs(15),
            Duration::from_secs(14),
            Duration::from_secs(13),
            Duration::from_secs(12),
            Duration::from_secs(11),
            Duration::from_secs(10),
            Duration::from_secs(9),
            Duration::from_secs(8),
            Duration::from_secs(7),
            Duration::from_secs(6),
            Duration::from_secs(5),
            Duration::from_secs(4),
            Duration::from_secs(3),
            Duration::from_secs(2),
            Duration::from_secs(1),
            Duration::from_secs(0),
        ];

        assert_eq!(res, periods_to_send_time_left_message_expected);
    }
}
