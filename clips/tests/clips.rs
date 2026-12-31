mod shared;

#[test]
fn pictures_become_videos_that_join() {
    shared::pictures_become_videos_that_join();
}

#[test]
fn the_largest_size_can_be_recorded() {
    shared::the_largest_size_can_be_recorded();
}

#[test]
#[ignore = "a measurement"]
fn writing_takes() {
    shared::writing_takes();
}

#[test]
fn a_recording_ends_by_itself() {
    shared::a_recording_ends_by_itself();
}

#[test]
fn a_picture_of_another_size_is_refused() {
    shared::a_picture_of_another_size_is_refused();
}
