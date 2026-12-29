//! One function for each thing that is checked, each over a window of its own.

mod forms;
mod looks;
mod main_window;
mod real;
mod reviewed;
mod upload_form;
mod uploads;

use gpui_kit::AsyncApp;

/// Fails the check, with words that say what was seen.
macro_rules! check {
    ($held:expr, $($words:tt)+) => {
        if !$held {
            return Err(format!($($words)+).into());
        }
    };
}
pub(crate) use check;

/// Runs the checks one after the other: they share the window's thread. The names of those that
/// failed are returned.
pub async fn all(wanted: &[String], cx: &mut AsyncApp) -> (usize, Vec<&'static str>) {
    let (mut passed, mut failed) = (0, Vec::new());
    macro_rules! run {
        ($($part:ident :: $name:ident),+ $(,)?) => {$(
            let name = stringify!($name);
            if wanted.is_empty() || wanted.iter().any(|word| name.contains(word.as_str())) {
                match $part::$name(cx).await {
                    Ok(()) => {
                        passed += 1;
                        println!("test {name} ... ok");
                    }
                    Err(error) => {
                        failed.push(name);
                        println!("test {name} ... FAILED\n    {error}");
                    }
                }
            }
        )+};
    }
    run!(
        looks::everything_has_a_name_in_every_look,
        looks::the_small_window_shows_one_part_at_a_time,
        looks::every_look_is_drawn_light_and_dark,
        looks::a_window_nobody_touches_does_not_redraw,
        main_window::buttons_do_what_they_say_in_every_look,
        main_window::the_streams_follow_a_click_and_the_arrow_keys,
        main_window::networks_are_hidden_and_shown,
        main_window::the_list_works_by_keyboard,
        main_window::a_download_is_run_by_keyboard_alone,
        main_window::the_filter_and_the_search_narrow_the_list,
        main_window::removing_asks_first_and_again_for_what_failed,
        main_window::clearing_the_finished_list_asks_first,
        main_window::a_refused_command_is_told,
        main_window::nothing_waits_for_the_engine,
        main_window::a_drive_that_cannot_answer_is_not_asked_all_the_time,
        main_window::a_gap_in_the_changes_is_mended,
        main_window::notices_and_a_stopped_engine_show,
        forms::a_new_download_by_keyboard,
        forms::a_link_is_looked_at_once_after_the_typing,
        forms::a_late_answer_about_an_old_link_is_dropped,
        forms::a_name_of_ones_own_stays,
        forms::too_little_room_stops_a_start,
        forms::a_link_of_one_stream_takes_one_network,
        forms::a_refused_start_keeps_the_form,
        forms::links_from_outside_open_the_form,
        forms::a_link_that_came_behind_settings_shows_once_they_close,
        forms::room_that_is_made_is_noticed,
        forms::every_part_is_in_reach_in_a_low_window,
        forms::a_changed_link_lets_go_of_the_one_handed_over,
        forms::a_link_of_the_browsers_is_not_looked_at_again,
        forms::an_edited_link_of_the_browsers_is_looked_at_anew,
        forms::the_browser_is_set_up_from_the_settings,
        forms::the_settings_say_whether_the_browser_reaches_it,
        forms::saving_says_that_lost_settings_are_right_again,
        forms::settings_are_saved_only_on_save,
        forms::any_number_of_downloads_may_run_at_once,
        forms::settings_that_make_no_sense_cannot_be_saved,
        forms::settings_that_are_refused_stay_open,
        forms::windows_entries_change_at_once,
        forms::the_look_is_chosen_and_kept,
        forms::a_network_is_edited,
        forms::a_broken_link_is_replaced,
        forms::the_welcome_comes_first,
        reviewed::the_small_details_keep_the_keyboard,
        reviewed::names_have_room_at_every_size,
        reviewed::windows_is_told_every_text,
        reviewed::a_failed_download_is_not_timed_on,
        reviewed::keys_leave_what_is_not_listed_alone,
        reviewed::a_menu_is_only_for_what_was_clicked,
        reviewed::both_menu_keys_open_the_menu,
        reviewed::headings_are_reached_by_tab,
        reviewed::the_page_is_out_of_reach_behind_a_form,
        reviewed::enter_on_a_choice_does_not_send_the_form,
        reviewed::quick_arrows_go_on_from_the_last_pick,
        reviewed::places_count_downloads_only,
        reviewed::a_long_network_name_stays_off_the_chart,
        reviewed::a_finished_chart_is_told_as_one,
        reviewed::the_speeds_take_the_room_where_there_are_no_chunks,
        reviewed::no_limit_is_on_and_off_again,
        reviewed::it_says_when_networks_cannot_be_used,
        reviewed::it_says_that_links_are_checked_without_a_proxy,
        reviewed::downloading_again_keeps_the_entry_until_then,
        reviewed::high_contrast_has_the_users_colours,
        reviewed::the_menu_of_a_ticked_row_is_for_all_ticked,
        uploads::the_upload_button_is_there_at_every_size,
        uploads::a_first_upload_to_a_console,
        uploads::the_last_server_and_folder_come_back,
        uploads::esc_leaves_the_servers_folders_first,
        uploads::a_folder_that_is_missing_is_asked_about,
        uploads::what_cannot_be_read_is_not_started,
        uploads::two_of_one_name_are_told_of,
        uploads::uploads_that_did_not_start_stay_in_the_form,
        uploads::many_uploads_are_asked_for_together,
        uploads::a_half_typed_server_is_not_thrown_away,
        uploads::the_choices_reach_the_engine,
        uploads::a_question_is_answered,
        uploads::nothing_is_replaced_without_choosing_it,
        uploads::a_login_is_asked_for_and_not_shown,
        uploads::stopping_says_what_becomes_of_the_file,
        uploads::several_are_stopped_at_once,
        uploads::uploads_never_get_what_is_for_downloads,
        uploads::details_never_say_more_than_is_known,
        uploads::a_finished_one_is_checked_again,
        uploads::a_folders_files_and_count,
        uploads::servers_are_kept_in_settings,
        uploads::a_failed_upload_says_so,
        real::a_folder_goes_up_from_the_window_to_a_server,
        real::a_wrong_port_is_told_of_and_not_kept,
        upload_form::what_upload_asks_is_never_scrolled_away,
        upload_form::the_forms_follow_the_keyboard,
        upload_form::the_form_shows_that_it_goes_on,
        upload_form::why_a_server_was_not_reached_is_said_and_it_is_not_kept,
        upload_form::a_saved_server_is_corrected_in_the_form,
        upload_form::an_upload_without_a_connection_says_so,
        upload_form::what_a_failed_upload_left_can_be_deleted,
        upload_form::thousands_of_files_do_not_hold_the_window_up,
        upload_form::the_files_of_a_folder_are_read_by_keyboard,
        upload_form::the_lists_of_files_fit_a_low_window,
        upload_form::nothing_is_said_of_a_login_before_it_is_known,
        upload_form::the_keyboard_is_never_lost,
        upload_form::a_silent_server_holds_nobody_up,
    );
    (passed, failed)
}
