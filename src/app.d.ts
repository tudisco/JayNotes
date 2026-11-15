declare global {
  namespace App {
    interface PageState {
      /** Phone layout: a note is open full-screen (system back returns to the list). */
      note?: boolean;
      /** Phone layout: the assistant is open full-screen (system back closes it). */
      chat?: boolean;
    }
  }
}

export {};
