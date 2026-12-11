# frozen_string_literal: true

module Temper
  # Client#graph: the generated GraphApi's operations, each made through Client#call, so
  # a graph read carries the client's credential exactly as every other surface's does
  # -- the bearer bound, a ClientCredentials mint repaired once on a 401, no
  # Authorization header under Ambient, and errors mapped to the gem's. A read is made up
  # to 3 times (2 retries) on a 5xx, a transport failure or a 429, and each attempt the
  # server admits spends the principal's graph budget.
  #
  # Each method keeps the generated name and signature, and forwards its arguments
  # untouched. The lists are explicit rather than reflected off GraphApi: a regenerated
  # operation must be classified a read or a write before it is reachable, because a read
  # retries and a write must not. spec/temper/client_graph_spec.rb fails until it is.
  class Graph
    # Every graph operation reads today. cogmap_neighborhood_slice is a POST only to carry
    # its seed set; it writes nothing, so it retries as search does.
    READS = %i[
      atlas_home
      cogmap_neighborhood_slice
      cogmap_panorama
      context_composition
      context_panorama
      entry
      region_composition
      traverse
    ].freeze

    # Operations that change something. Made once, never retried, as Client#call makes
    # any write.
    WRITES = %i[].freeze

    def initialize(client)
      @client = client
    end

    def self.route(operation, idempotent:)
      [operation, :"#{operation}_with_http_info"].each do |name|
        define_method(name) do |*args|
          @client.call(idempotent: idempotent) { |api| Generated::GraphApi.new(api).public_send(name, *args) }
        end
      end
    end
    private_class_method :route

    READS.each { |operation| route(operation, idempotent: true) }
    WRITES.each { |operation| route(operation, idempotent: false) }
  end
end
