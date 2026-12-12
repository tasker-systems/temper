# frozen_string_literal: true

module Temper
  # The wait one Retry-After value names, in whole seconds, or nil when it names none.
  #
  # RFC 9110 allows delay-seconds (what temper's server sends) or an HTTP-date in any of its three
  # forms, which an intermediary may send and which counts down from `now` (epoch seconds). A
  # part-second rounds up, so the wait is never shorter than the one named, and a date already
  # past is 0. Anything else names no wait: a negative or fractional number, prose, a date that is
  # not an HTTP-date (a numeric offset, another zone) or not a calendar date, and delay-seconds over
  # MAX_SECONDS. Guessing a duration from such a value would not be honest.
  module RetryAfter
    # 2**53 - 1, the largest integer temper-ts can hold exactly. The three SDKs share the bound,
    # and a larger value names no wait in each.
    MAX_SECONDS = (2**53) - 1

    MONTHS = %w[Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec].freeze
    MONTH = "(?<month>#{MONTHS.join('|')})".freeze
    DAY = '(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun)'
    LONG_DAY = '(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday)'
    CLOCK = '(?<hour>\d{2}):(?<minute>\d{2}):(?<second>\d{2})'
    # IMF-fixdate, RFC 850 and asctime. Each names its captures, so one reader serves all three.
    FORMS = [
      /\A#{DAY}, (?<day>\d{2}) #{MONTH} (?<year>\d{4}) #{CLOCK} GMT\z/,
      /\A#{LONG_DAY}, (?<day>\d{2})-#{MONTH}-(?<two_digit_year>\d{2}) #{CLOCK} GMT\z/,
      /\A#{DAY} #{MONTH} (?<day> \d|\d{2}) #{CLOCK} (?<year>\d{4})\z/
    ].freeze
    DAYS_IN_MONTH = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31].freeze
    # Space and horizontal tab, as bytes.
    BLANKS = [0x20, 0x09].freeze
    private_constant :BLANKS, :MONTHS, :MONTH, :DAY, :LONG_DAY, :CLOCK, :FORMS, :DAYS_IN_MONTH

    module_function

    def seconds(raw, now)
      # A header whose bytes are not valid in its encoding names no wait; matching it would raise.
      return nil unless raw.valid_encoding?

      value = trim(raw)
      return delay_seconds(value) if value.match?(/\A\d+\z/)

      at = http_date(value)
      at && [(at - now).ceil, 0].max
    end

    # RFC 9110's optional whitespace, spaces and tabs, off both ends; String#strip would also take
    # a NUL. A scan by byte from each end, so a long run of blanks costs linear time: a trailing
    # /[ \t]+\z/ backtracks quadratically on a run followed by anything else, on a Ruby without
    # regex memoization (before 3.2). Neither byte occurs inside a multi-byte UTF-8 character.
    def trim(raw)
      first = 0
      first += 1 while first < raw.bytesize && BLANKS.include?(raw.getbyte(first))
      last = raw.bytesize
      last -= 1 while last > first && BLANKS.include?(raw.getbyte(last - 1))
      raw.byteslice(first, last - first)
    end

    # The length check spares Integer() an arbitrarily long string.
    def delay_seconds(value)
      return nil if value.sub(/\A0+/, '').length > MAX_SECONDS.to_s.length

      seconds = Integer(value, 10)
      seconds <= MAX_SECONDS ? seconds : nil
    end

    # An HTTP-date as epoch seconds: IMF-fixdate, RFC 850 or asctime, and a real calendar date.
    def http_date(value)
      fields = date_fields(value)
      fields && valid?(fields) ? Time.utc(*fields[0, 5]).to_i + fields[5] : nil
    end

    # [year, month, day, hour, minute, second] from whichever form matches, or nil.
    def date_fields(value)
      match = FORMS.lazy.filter_map { |form| form.match(value) }.first
      return nil unless match

      [year_of(match), MONTHS.index(match[:month]) + 1, match[:day].to_i,
       match[:hour].to_i, match[:minute].to_i, match[:second].to_i]
    end

    # A two-digit RFC 850 year below 50 is 20xx, and 19xx otherwise, as Time.httpdate reads it.
    def year_of(match)
      return match[:year].to_i if match.names.include?('year')

      two_digit = match[:two_digit_year].to_i
      two_digit + (two_digit < 50 ? 2000 : 1900)
    end

    # A second of 60 is a leap second, which counts as the next minute's first.
    def valid?(fields)
      year, month, day, hour, minute, second = fields
      year >= 1 && day.between?(1, days_in_month(year, month)) && hour <= 23 && minute <= 59 && second <= 60
    end

    def days_in_month(year, month)
      return 29 if month == 2 && (((year % 4).zero? && (year % 100).nonzero?) || (year % 400).zero?)

      DAYS_IN_MONTH[month - 1]
    end
  end
end
