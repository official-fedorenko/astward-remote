package tech.fedorenko.remote;

/** Отказ, который увидят в панели: код для программы и понятные слова для человека. */
final class Refusal extends Exception {
    final String code;

    Refusal(String code, String message) {
        super(message);
        this.code = code;
    }

    /** Чего-то не разрешил владелец; где это включить, сказано в приложении. */
    static Refusal notAllowed(String what) {
        return new Refusal(
                "no_privilege",
                "Телефон этого не разрешил: откройте на нём Astward Remote и включите «"
                        + what
                        + "»");
    }
}
