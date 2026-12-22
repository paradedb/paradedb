# ActiveSupport 8.1 passes JSON.parse a positional options hash, which json 3 rejects.
gem "json", "< 3"

require "active_record"
require "parade_db"

require "prism"

ActiveRecord::Base.establish_connection(ENV.fetch("DATABASE_URL"))

class ApplicationRecord < ActiveRecord::Base
  self.abstract_class = true
end

require_relative "verify/fixtures/mock_item"

# Evaluate each console expression, including multiple queries in one block.
path = ARGV.fetch(0)
source = File.read(path)
context = binding
statements = Prism.parse(source).value.statements.body
statements.each_with_index do |statement, index|
  first = statement.location.start_offset
  last = statements[index + 1]&.location&.start_offset || source.bytesize
  result = eval(source.byteslice(first...last), context, path, statement.location.start_line)
  result.load if result.is_a?(ActiveRecord::Relation) && statement.is_a?(Prism::CallNode)
end
