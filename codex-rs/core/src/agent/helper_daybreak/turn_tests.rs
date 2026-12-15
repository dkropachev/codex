use super::*;
use codex_protocol::openai_models::ModelAccessPrograms;
use pretty_assertions::assert_eq;

#[test]
fn missing_metadata_and_unset_choice_preserve_implicit_selection() {
    let mut model = codex_models_manager::bundled_models_response()
        .unwrap()
        .models
        .remove(/*index*/ 0);
    model.available_access_programs = None;
    assert_eq!(
        select_program(
            &model,
            SavedDaybreakChoice::Off,
            SavedProgramContext::Helper
        ),
        Ok(None)
    );
    for cyber in [vec![], vec![CyberAccessProgram::DaybreakRed]] {
        model.available_access_programs = Some(ModelAccessPrograms {
            cyber,
            daybreak_availability: Default::default(),
        });
        assert_eq!(
            select_program(
                &model,
                SavedDaybreakChoice::Unset,
                SavedProgramContext::Helper
            ),
            Ok(None)
        );
        assert!(
            select_program(
                &model,
                SavedDaybreakChoice::Off,
                SavedProgramContext::Helper
            )
            .unwrap_err()
            .contains("does not advertise Standard")
        );
    }
}
